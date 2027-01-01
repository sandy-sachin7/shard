use crate::auth;
use crate::branch;
use crate::chunk_codec;
use crate::chunker::{self, Chunk};
use crate::commit::Commit;
use crate::compression::Compression;
use crate::config;
use crate::encryption;
use crate::error::ShardError;
use crate::fs_util::{atomic_write, safe_repo_join, validate_object_id, PinnedRepoDir};
use crate::gc;
use crate::index::Index;
use crate::keychain;
use crate::manifest::FileManifest;
use crate::metadata::{self, MetadataFormat};
use crate::store::Store;
use crate::wal;
use anyhow::Result;
use ed25519_dalek::{Signer, Verifier};
use serde::{Deserialize, Serialize};
use shard_crypto::KeyPair;
use similar::TextDiff;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{error, warn};

pub fn init(
    path: &Path,
    backend: &str,
    compression_algo: &str,
    chunker_mode: &str,
    chunk_size: Option<u64>,
    is_private: bool,
    json: bool,
) -> Result<()> {
    init_with_passphrase(
        path,
        backend,
        compression_algo,
        chunker_mode,
        chunk_size,
        is_private,
        json,
        "",
    )
}

#[allow(clippy::too_many_arguments)]
pub fn init_with_passphrase(
    path: &Path,
    backend: &str,
    compression_algo: &str,
    chunker_mode: &str,
    chunk_size: Option<u64>,
    is_private: bool,
    json: bool,
    passphrase: &str,
) -> Result<()> {
    crate::metrics::METRICS
        .ops_init
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "init", || {
        let shard_dir = path.join(".shard");
        if shard_dir.exists() {
            return Err(ShardError::AlreadyInitialized(shard_dir.display().to_string()).into());
        }

        // Build and validate config BEFORE creating repo directories
        let mut config = BTreeMap::new();
        if is_private {
            config.insert("private".to_string(), "true".to_string());
        }
        config.insert("storage_backend".to_string(), backend.to_string());
        config.insert(
            "serialization_format".to_string(),
            MetadataFormat::Json.config_value().to_string(),
        );
        config.insert("compression".to_string(), compression_algo.to_string());
        let normalized_chunker = match chunker_mode {
            "rabin" => "fastcdc",
            other => other,
        };
        config.insert("chunker_mode".to_string(), normalized_chunker.to_string());
        match normalized_chunker {
            "fastcdc" => {
                let cs = chunk_size.unwrap_or(4_194_304);
                let min = (cs / 4).max(1);
                let max = (cs * 2).min(chunker::MAX_CHUNK_SIZE as u64);
                config.insert("chunk_min".to_string(), min.to_string());
                config.insert("chunk_avg".to_string(), cs.to_string());
                config.insert("chunk_max".to_string(), max.to_string());
            }
            _ => {
                let cs = chunk_size.unwrap_or(4_194_304);
                config.insert("chunk_size".to_string(), cs.to_string());
            }
        }
        let cfg_errors = config::validate_config(&config);
        if !cfg_errors.is_empty() {
            return Err(ShardError::InvalidConfig(cfg_errors.join("; ")).into());
        }

        fs::create_dir_all(shard_dir.join("objects"))?;
        fs::create_dir_all(shard_dir.join("keys"))?;
        fs::create_dir_all(shard_dir.join("refs").join("heads"))?;
        branch::set_head_branch(&shard_dir, "main")?;

        let keys = KeyPair::generate();
        keys.save_with_passphrase(&shard_dir.join("keys"), passphrase)?;
        if !passphrase.is_empty() {
            auth::cache_passphrase(passphrase)?;
        }
        if let Some(global) = auth::global_keys_dir() {
            if !global.join("secret.key").exists() {
                fs::create_dir_all(&global).ok();
                let _ = keys.save_with_passphrase(&global, passphrase);
                let _ = keychain::init_keychain(&global);
            }
        }
        keychain::init_keychain(&shard_dir.join("keys"))?;

        let pubkey = fs::read(shard_dir.join("keys/public.key"))?;
        let repo_id = blake3::hash(&pubkey).to_hex().to_string();
        config.insert("repo_id".to_string(), repo_id);

        if is_private {
            let key = encryption::generate_repo_key();
            encryption::save_repo_key_with_passphrase(&shard_dir.join("keys"), &key, passphrase)?;
        }

        crate::save_config(&shard_dir, &config)?;

        let chunker_desc = if normalized_chunker == "fastcdc" {
            format!(
                "fastcdc (avg {} bytes)",
                config
                    .get("chunk_avg")
                    .map(|s| s.as_str())
                    .unwrap_or("4 MiB")
            )
        } else {
            format!(
                "fixed ({} bytes)",
                config
                    .get("chunk_size")
                    .map(|s| s.as_str())
                    .unwrap_or("4 MiB")
            )
        };
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "path": shard_dir.display().to_string(),
                    "backend": backend,
                    "compression": compression_algo,
                    "chunker": chunker_desc,
                    "private": is_private,
                }))?
            );
        } else {
            println!(
                "Initialized empty Shard repository in {} with {} storage (compression: {}, chunking: {})",
                shard_dir.display(),
                backend,
                compression_algo,
                chunker_desc,
            );
        }
        Ok(())
    })
}

pub(crate) fn relative_path(base_root: &Path, file_path: &Path) -> String {
    let repo = base_root
        .canonicalize()
        .unwrap_or_else(|_| base_root.to_path_buf());
    let file = file_path
        .canonicalize()
        .unwrap_or_else(|_| file_path.to_path_buf());
    file.strip_prefix(&repo)
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_else(|_| {
            file_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        })
}

fn detect_content_type(file_path: &Path) -> Option<String> {
    let ext = file_path.extension()?.to_str()?.to_lowercase();
    let mime = match ext.as_str() {
        "txt" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "yaml" | "yml" => "application/x-yaml",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "py" => "text/x-python",
        "rs" => "text/x-rust",
        "ts" => "text/x-typescript",
        "js" => "application/javascript",
        "wasm" => "application/wasm",
        "toml" => "application/toml",
        "xml" => "application/xml",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "bin" => "application/octet-stream",
        "pt" | "pth" | "ckpt" | "safetensors" => "application/x-model",
        _ => return None,
    };
    Some(mime.to_string())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn add_file(
    base_root: &Path,
    file_path: &Path,
    store: &Store,
    index: &mut Index,
    compression: &Compression,
    chunker_mode: &chunker::ChunkerMode,
    cipher: Option<&encryption::RepoCipher>,
    json: bool,
) -> Result<()> {
    let file = fs::File::open(file_path)?;
    let mut chunker = match chunker_mode {
        chunker::ChunkerMode::Fixed { chunk_size } => {
            chunker::Chunker::new_fixed(Box::new(file), *chunk_size)
        }
        chunker::ChunkerMode::FastCdc { min, avg, max } => {
            chunker::Chunker::new_fastcdc(Box::new(file), *min, *avg, *max)
        }
    };
    let mut chunk_hashes = Vec::new();
    let mut total_size = 0;
    let want_encrypted = cipher.is_some();

    while let Some(chunk) = chunker.next_chunk()? {
        let hash = chunk.hash;
        let hash_hex = hash.to_hex().to_string();

        // Dedup hit check: skip re-compressing/re-encrypting when an existing
        // self-describing SHRD envelope matches our encryption security requirement.
        let mut need_write = true;
        let mut overwrite = false;
        if store.has_chunk(&hash_hex) {
            // Peek only the 8-byte SHRD header instead of reading the entire 4 MiB chunk.
            if let Ok(existing_hdr) = store.peek_chunk_header(&hash_hex, 8) {
                if let Some(hdr) = chunk_codec::parse_header(&existing_hdr) {
                    if hdr.encrypted == want_encrypted {
                        // Self-describing envelope already matches privacy mode; decode
                        // automatically reads its own compression flag — safe dedup hit!
                        need_write = false;
                    } else {
                        // Privacy mode changed (e.g. unencrypted -> encrypted): overwrite safely
                        overwrite = true;
                    }
                } else {
                    // Legacy blob without SHRD header: upgrade cleanly if encoding changed
                    overwrite = true;
                }
            }
        }

        if need_write {
            let stored_data =
                chunk_codec::encode_chunk(&hash_hex, &chunk.data, *compression, cipher)?;
            let stored = Chunk {
                hash,
                data: stored_data,
                offset: chunk.offset,
            };
            if overwrite {
                store.put_chunk_overwrite(&stored)?;
            } else {
                store.put_chunk(&stored)?;
            }
            crate::metrics::METRICS
                .chunks_written
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::metrics::METRICS.bytes_written.fetch_add(
                chunk.data.len() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }

        chunk_hashes.push(hash_hex);
        total_size += chunk.data.len() as u64;
    }

    let name = relative_path(base_root, file_path);
    if name == ".shard.lock" {
        anyhow::bail!("cannot add the internal repository lock file");
    }
    let manifest = FileManifest {
        name: name.clone(),
        size: total_size,
        chunks: chunk_hashes.clone(),
        content_type: detect_content_type(file_path),
        compression: compression.as_str().to_string(),
        merkle_root: Some(FileManifest::merkle_root(&chunk_hashes)),
        created_by: None,
        created_at: None,
        signature: None,
    };

    index.removed.retain(|r| r != &name);
    index.files.insert(name.clone(), manifest);
    if !json {
        println!("Added {} ({})", name, total_size);
    }
    Ok(())
}

pub fn recover(path: &Path, json: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_recover
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "recover", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        wal::recover(&shard_dir)?;
        recover_checkout_journal(path, &shard_dir)?;
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({"status": "recovery complete"}))?
            );
        } else {
            println!("Recovery complete.");
        }
        Ok(())
    })
}

pub fn health(path: &Path, json: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_health
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "health", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }

        let mut issues: Vec<String> = Vec::new();

        let objects_ok = shard_dir.join("objects").exists();
        if !objects_ok {
            issues.push("objects directory missing".to_string());
        }

        let config_ok = shard_dir.join("config.json").exists();
        if config_ok {
            match crate::load_config(&shard_dir) {
                Ok(c) => {
                    for err in config::validate_config(&c) {
                        issues.push(format!("config invalid: {}", err));
                    }
                }
                Err(e) => {
                    issues.push(format!("config.json corrupt: {}", e));
                }
            }
        } else {
            issues.push("config.json missing".to_string());
        }

        let keys_dir = shard_dir.join("keys");
        let keys_ok = keys_dir.join("secret.key").exists() && keys_dir.join("public.key").exists();
        if !keys_ok {
            issues.push("keys missing (secret.key and/or public.key)".to_string());
        }

        let wal_has_entries = shard_dir.join("wal.log").exists()
            && fs::metadata(shard_dir.join("wal.log"))
                .map(|m| m.len() > 0)
                .unwrap_or(false);

        let store_result = Store::open(&shard_dir);
        let object_count = match &store_result {
            Ok(store) => store.iter_chunks().map(|c| c.len() as u64).unwrap_or(0),
            Err(e) => {
                issues.push(format!("store error: {}", e));
                0
            }
        };

        let (branch, head) = branch::resolve_head(&shard_dir)
            .ok()
            .unwrap_or((None, None));
        let branch_count = branch::list_branches(&shard_dir)
            .map(|(_, b)| b.len() as u64)
            .unwrap_or(0);
        let tags_count = crate::load_tags(&shard_dir)
            .map(|t| t.len() as u64)
            .unwrap_or(0);
        let disk_usage = dir_size(&shard_dir);
        let key_valid = auth::load_keypair(&shard_dir).is_ok();
        let metrics_snapshot = crate::metrics::METRICS.snapshot();

        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "status": if issues.is_empty() { "healthy" } else { "degraded" },
                    "shard_dir": shard_dir.display().to_string(),
                    "objects_ok": objects_ok,
                    "config_ok": config_ok,
                    "keys_ok": keys_ok && key_valid,
                    "wal_pending": wal_has_entries,
                    "object_count": object_count,
                    "current_branch": branch,
                    "head_commit": head,
                    "branch_count": branch_count,
                    "tag_count": tags_count,
                    "disk_usage_bytes": disk_usage,
                    "issues": issues,
                    "metrics": metrics_snapshot,
                }))?
            );
        } else {
            if issues.is_empty() {
                println!("Health: OK");
            } else {
                println!("Health: DEGRADED");
                for issue in &issues {
                    warn!("  - {}", issue);
                }
            }
            println!("  Objects: {}", object_count);
            println!("  Branches: {}, Tags: {}", branch_count, tags_count);
            println!("  Current branch: {:?}", branch);
            println!("  HEAD: {:?}", head);
            println!("  WAL pending: {}", wal_has_entries);
            println!("  Disk usage: {} bytes", disk_usage);
        }

        if !issues.is_empty() {
            anyhow::bail!("health check found {} issue(s)", issues.len());
        }
        Ok(())
    })
}

fn dir_size(path: &Path) -> u64 {
    ignore::WalkBuilder::new(path)
        .hidden(false)
        .ignore(false)
        .git_ignore(false)
        .build()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

pub fn get_metrics() -> crate::metrics::MetricsSnapshot {
    crate::metrics::METRICS.snapshot()
}

pub fn add(path: &Path, file_path: &Path, json: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_add
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "add", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }

        wal::recover(&shard_dir)?;
        recover_checkout_journal(path, &shard_dir)?;

        let config = crate::load_config(&shard_dir)?;
        let compression: Compression = config
            .get("compression")
            .map(|s| s.as_str())
            .unwrap_or("zstd")
            .parse()?;

        let chunker_mode = chunker::ChunkerMode::from_config(&config);
        let fmt = MetadataFormat::from_config(&config);

        let store = Store::open(&shard_dir)?;
        let mut index = Index::load(&shard_dir.join("index"), &fmt)?;
        let cipher = auth::maybe_load_cipher(&shard_dir)?;
        let include_hidden = config
            .get("hidden_files_enabled")
            .map(|s| s.as_str() == "true")
            .unwrap_or(false);

        let resolved_target = if file_path.is_relative() {
            path.join(file_path)
        } else {
            file_path.to_path_buf()
        };

        if resolved_target.is_dir() {
            let mut builder = ignore::WalkBuilder::new(&resolved_target);
            builder.hidden(!include_hidden);
            builder.add_custom_ignore_filename(".shardignore");
            builder.filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                name != ".shard" && name != ".git" && name != ".shard.lock"
            });

            for entry in builder.build() {
                let entry = entry.map_err(|e| anyhow::anyhow!("{}", e))?;
                if entry.file_type().is_some_and(|ft| ft.is_file()) {
                    add_file(
                        path,
                        entry.path(),
                        &store,
                        &mut index,
                        &compression,
                        &chunker_mode,
                        cipher.as_ref(),
                        json,
                    )?;
                }
            }
        } else {
            add_file(
                path,
                &resolved_target,
                &store,
                &mut index,
                &compression,
                &chunker_mode,
                cipher.as_ref(),
                json,
            )?;
        }

        store.flush()?;
        index.save(&shard_dir.join("index"), &fmt)?;
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({"status": "added"}))?
            );
        }
        Ok(())
    })
}

pub fn commit(path: &Path, message: &str, author: &str, json: bool) -> Result<String> {
    crate::metrics::METRICS
        .ops_commit
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "commit", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        wal::recover(&shard_dir)?;
        recover_checkout_journal(path, &shard_dir)?;
        let store = Store::open(&shard_dir)?;
        commit_with_store(path, &shard_dir, &store, message, author, json)
    })
}

/// Commit staged files using an already-opened `Store` (avoids Sled double-open lock errors
/// when invoked from `import()` under an existing write lock).
pub(crate) fn commit_with_store(
    _path: &Path,
    shard_dir: &Path,
    store: &Store,
    message: &str,
    author: &str,
    json: bool,
) -> Result<String> {
    let config = crate::load_config(shard_dir)?;
    let fmt = MetadataFormat::from_config(&config);

    let mut index = Index::load(&shard_dir.join("index"), &fmt)?;
    if index.files.is_empty() && index.removed.is_empty() {
        anyhow::bail!("nothing to commit (stage files with `shard add` first)");
    }

    let head_path = shard_dir.join("HEAD");
    let (current_branch, parent_id) = branch::resolve_head(shard_dir)?;

    // WAL: back up HEAD, active branch ref, and index before mutating
    let wal = wal::Wal::new(shard_dir);
    let head_backup = fs::read_to_string(&head_path).ok();
    let branch_ref_backup = current_branch.as_ref().and_then(|b| {
        let p = shard_dir.join("refs").join("heads").join(b);
        fs::read_to_string(p).ok()
    });
    let index_backup = fs::read(shard_dir.join("index")).unwrap_or_default();
    wal.append(&wal::WalEntry::CommitBegin {
        head_backup,
        branch_name: current_branch.clone(),
        branch_ref_backup,
        index_backup,
    })?;

    // 1. Carry forward unmodified manifests from parent commit (true VCS snapshot semantics)
    let mut snapshot_manifests: BTreeMap<String, String> = BTreeMap::new();
    if let Some(ref pid) = parent_id {
        let parent_commit = load_commit(store, pid)?;
        for mid in &parent_commit.manifests {
            let data = store.get_chunk(mid)?;
            let m: FileManifest = metadata::deserialize(&data)?;
            snapshot_manifests.insert(m.name, mid.clone());
        }
    }

    // Apply explicit staged removals
    for removed_name in &index.removed {
        snapshot_manifests.remove(removed_name);
    }

    // 2. Store newly staged manifests (signed) and overlay onto snapshot
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let keys = auth::load_keypair(shard_dir)?;
    let signing_key = keys.signing_key;

    for (name, manifest) in index.files.iter_mut() {
        manifest.created_by = Some(author.to_string());
        manifest.created_at = Some(timestamp);

        let mut unsigned = manifest.clone();
        unsigned.signature = None;
        let canonical = metadata::serialize_for_signing(&unsigned)?;
        let sig = signing_key.sign(&canonical);
        manifest.signature = Some(hex::encode(sig.to_bytes()));

        let encoded = metadata::serialize(manifest, &fmt)?;
        let hash = blake3::hash(&encoded);
        store.put_chunk(&Chunk {
            hash,
            data: encoded,
            offset: 0,
        })?;
        snapshot_manifests.insert(name.clone(), hash.to_hex().to_string());
    }

    let mut manifest_ids: Vec<String> = snapshot_manifests.into_values().collect();
    manifest_ids.sort();
    manifest_ids.dedup();

    // 3. Build & sign commit
    let mut parents = Vec::new();
    if let Some(pid) = parent_id {
        parents.push(pid);
    }

    let public_key_hex = hex::encode(keys.verifying_key.to_bytes());
    let key_id = keychain::get_current_key_id(&shard_dir.join("keys")).ok();
    let mut commit = Commit {
        commit_id: String::new(),
        parents,
        manifests: manifest_ids,
        author: author.to_string(),
        message: message.to_string(),
        timestamp,
        public_key: Some(public_key_hex),
        signature: None,
        key_id,
    };

    let json_unsigned = metadata::serialize_for_signing(&commit)?;
    let signature = signing_key.sign(&json_unsigned);
    commit.signature = Some(hex::encode(signature.to_bytes()));

    let encoded = metadata::serialize(&commit, &fmt)?;
    let hash = blake3::hash(&encoded);
    store.put_chunk(&Chunk {
        hash,
        data: encoded,
        offset: 0,
    })?;
    // Flush store BEFORE updating refs/HEAD for crash durability
    store.flush()?;

    let commit_id = hash.to_hex().to_string();
    if has_dag_cycle(store, &commit.parents, &commit_id)? {
        anyhow::bail!(
            "Cycle detected: commit {} is already an ancestor of one or more parents",
            commit_id
        );
    }

    // 4. Update branch ref and HEAD atomically
    if let Some(ref branch_name) = current_branch {
        branch::update_branch_ref(shard_dir, branch_name, &commit_id)?;
        branch::set_head_branch(shard_dir, branch_name)?;
    } else {
        branch::set_head_commit(shard_dir, &commit_id)?;
    }

    // 5. Clear index atomically
    index.files.clear();
    index.removed.clear();
    index.save(&shard_dir.join("index"), &fmt)?;

    // WAL: mark commit complete
    wal.append(&wal::WalEntry::CommitEnd)?;
    wal.truncate()?;

    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "commit_id": commit_id,
                "message": message,
            }))?
        );
    } else {
        println!("Committed {} ({})", commit_id, message);
    }
    Ok(commit_id)
}

pub fn verify(path: &Path, commit_id: &str, json: bool) -> Result<()> {
    verify_with_options(path, commit_id, json, false)
}

pub fn verify_with_options(
    path: &Path,
    commit_id: &str,
    json: bool,
    allow_unsigned: bool,
) -> Result<()> {
    crate::metrics::METRICS
        .ops_verify
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "verify", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }

        validate_object_id(commit_id)?;
        let store = Store::open(&shard_dir)?;
        let cipher = auth::maybe_load_cipher(&shard_dir)?;
        let commit_data = store.get_chunk(commit_id)?;

        let stored_hash = blake3::hash(&commit_data).to_hex().to_string();
        if stored_hash != commit_id {
            return Err(ShardError::HashMismatch {
                kind: "commit",
                id: commit_id.to_string(),
                expected: commit_id.to_string(),
                actual: stored_hash,
            }
            .into());
        }

        let commit: Commit = metadata::deserialize(&commit_data)?;
        let verified_vk =
            auth::verify_commit_signature(&shard_dir, commit_id, &commit, allow_unsigned, true)?;
        let sig_verified = verified_vk.is_some();

        if !json {
            if let Some(ref kid) = commit.key_id {
                if keychain::resolve_public_key(&shard_dir.join("keys"), kid).is_ok() {
                    println!("Keychain: key {} was active at commit time.", kid);
                }
            }
            if sig_verified {
                println!("Signature verified.");
            } else {
                println!("Warning: Commit is unsigned (--allow-unsigned enabled).");
            }
        }

        let trusted_keys = auth::load_trusted_keys(&shard_dir)?;
        let mut files_checked = 0u64;

        for manifest_id in &commit.manifests {
            validate_object_id(manifest_id)?;
            let manifest_data = store.get_chunk(manifest_id)?;
            let hash = blake3::hash(&manifest_data).to_hex().to_string();
            if hash != *manifest_id {
                return Err(ShardError::HashMismatch {
                    kind: "manifest",
                    id: manifest_id.clone(),
                    expected: manifest_id.clone(),
                    actual: hash,
                }
                .into());
            }

            let manifest: FileManifest = metadata::deserialize(&manifest_data)?;

            // Verify manifest signature against the commit's verified key or any trusted key
            // (carried-forward manifests from earlier commits may have been signed by an
            // earlier rotated key from the same trusted keychain).
            if let Some(sig_hex) = &manifest.signature {
                let mut unsigned = manifest.clone();
                unsigned.signature = None;
                let canonical = metadata::serialize_for_signing(&unsigned)?;
                let sig_bytes = hex::decode(sig_hex)?;
                let sig_arr: [u8; 64] = sig_bytes.as_slice().try_into().map_err(|_| {
                    ShardError::SignatureVerificationFailed(
                        "invalid manifest signature length".into(),
                    )
                })?;
                let sig = ed25519_dalek::Signature::from_bytes(&sig_arr);

                let ok_commit_key = verified_vk
                    .as_ref()
                    .map(|vk| vk.verify(&canonical, &sig).is_ok())
                    .unwrap_or(false);
                let ok_trusted = ok_commit_key
                    || trusted_keys
                        .iter()
                        .any(|vk| vk.verify(&canonical, &sig).is_ok());
                if !ok_trusted {
                    return Err(ShardError::SignatureVerificationFailed(format!(
                        "manifest signature verification failed for '{}'",
                        manifest.name
                    ))
                    .into());
                }
                if !json {
                    println!("  Manifest signature verified for: {}", manifest.name);
                }
            }

            let compression = manifest.compression.parse::<Compression>()?;
            if !json {
                println!(
                    "Verifying file: {} (compression: {})",
                    manifest.name, manifest.compression
                );
            }

            if let Some(ref mr) = manifest.merkle_root {
                let computed = FileManifest::merkle_root(&manifest.chunks);
                if mr != &computed {
                    anyhow::bail!(
                        "merkle root mismatch for '{}': manifest says {} but computed {}",
                        manifest.name,
                        mr,
                        computed
                    );
                }
            }

            for chunk_id in &manifest.chunks {
                validate_object_id(chunk_id)?;
                let chunk_data = store.get_chunk(chunk_id)?;
                let _plaintext =
                    chunk_codec::decode_chunk(chunk_id, &chunk_data, compression, cipher.as_ref())?;
            }
            files_checked += 1;
        }

        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "commit_id": commit_id,
                    "verified": true,
                    "signature_verified": sig_verified,
                    "files_checked": files_checked,
                }))?
            );
        } else {
            println!("Verification successful.");
        }
        Ok(())
    })
}

pub(crate) fn load_commit(store: &Store, commit_id: &str) -> Result<Commit> {
    validate_object_id(commit_id)?;
    let data = store.get_chunk(commit_id)?;
    let mut commit: Commit = metadata::deserialize(&data)?;
    commit.commit_id = commit_id.to_string();
    Ok(commit)
}

fn has_dag_cycle(store: &Store, parents: &[String], commit_id: &str) -> Result<bool> {
    let mut seen = HashSet::new();
    let mut stack: Vec<String> = parents.to_vec();
    while let Some(cid) = stack.pop() {
        if cid == commit_id {
            return Ok(true);
        }
        if !seen.insert(cid.clone()) {
            continue;
        }
        if let Ok(data) = store.get_chunk(&cid) {
            if let Ok(commit) = metadata::deserialize::<Commit>(&data) {
                for p in &commit.parents {
                    stack.push(p.clone());
                }
            }
        }
    }
    Ok(false)
}

#[derive(Serialize)]
pub struct LogEntry {
    pub commit_id: String,
    pub parents: Vec<String>,
    pub manifests: Vec<String>,
    pub author: String,
    pub message: String,
    pub timestamp: u64,
    pub signature: Option<String>,
}

impl From<Commit> for LogEntry {
    fn from(c: Commit) -> Self {
        LogEntry {
            commit_id: c.commit_id,
            parents: c.parents,
            manifests: c.manifests,
            author: c.author,
            message: c.message,
            timestamp: c.timestamp,
            signature: c.signature,
        }
    }
}

pub fn log_entries(path: &Path, limit: Option<usize>) -> Result<Vec<LogEntry>> {
    crate::with_read_op(path, "log", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let store = Store::open(&shard_dir)?;
        let (_, head_commit) = branch::resolve_head(&shard_dir)?;
        let head = head_commit.ok_or_else(|| {
            anyhow::anyhow!("no commits yet (run `shard commit` after adding files)")
        })?;

        let mut entries: Vec<LogEntry> = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([head]);

        while let Some(cid) = queue.pop_front() {
            if let Some(max) = limit {
                if entries.len() >= max {
                    break;
                }
            }
            if !seen.insert(cid.clone()) {
                continue;
            }
            let commit = load_commit(&store, &cid)?;
            for parent in &commit.parents {
                queue.push_back(parent.clone());
            }
            entries.push(commit.into());
        }
        Ok(entries)
    })
}

pub fn log_cmd(path: &Path, json: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_log
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let entries = log_entries(path, None)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else {
        for entry in &entries {
            let ts = {
                let secs = entry.timestamp as i64;
                let tm = time::OffsetDateTime::from_unix_timestamp(secs)
                    .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
                tm.format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_else(|_| entry.timestamp.to_string())
            };
            println!("commit {}", entry.commit_id);
            if !entry.parents.is_empty() {
                println!("parents: {}", entry.parents.join(" "));
            }
            println!("author: {}", entry.author);
            println!("date:   {}", ts);
            println!();
            for line in entry.message.lines() {
                println!("    {}", line);
            }
            println!();
        }
    }
    Ok(())
}

/// Stream a file manifest's chunks directly to `dest_path` using a `BufWriter`,
/// verifying every chunk hash on the fly (bounded memory regardless of file size).
fn stage_manifest_to_temp(
    store: &Store,
    manifest: &FileManifest,
    dest_root: &Path,
    cipher: Option<&encryption::RepoCipher>,
) -> Result<(std::path::PathBuf, tempfile::NamedTempFile)> {
    let dest_path = safe_repo_join(dest_root, &manifest.name)?;
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let compression = manifest.compression.parse::<Compression>()?;

    let parent = dest_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("destination path has no parent"))?;
    let name = dest_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = tempfile::Builder::new()
        .prefix(&format!(".{}.shardtmp.", name))
        .tempfile_in(parent)?;

    {
        let mut writer = BufWriter::new(tmp.as_file());
        for chunk_id in &manifest.chunks {
            let stored = store.get_chunk(chunk_id)?;
            let plaintext = chunk_codec::decode_chunk(chunk_id, &stored, compression, cipher)?;
            writer.write_all(&plaintext)?;
        }
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    Ok((dest_path, tmp))
}

pub(crate) fn stream_manifest_to_file(
    store: &Store,
    manifest: &FileManifest,
    dest_root: &Path,
    cipher: Option<&encryption::RepoCipher>,
) -> Result<std::path::PathBuf> {
    let (dest_path, tmp) = stage_manifest_to_temp(store, manifest, dest_root, cipher)?;
    let parent = dest_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("destination path has no parent"))?;
    tmp.persist(&dest_path).map_err(|e| e.error)?;
    crate::fs_util::fsync_dir(parent);
    Ok(dest_path)
}

fn reconstruct_file_bounded(
    store: &Store,
    manifest: &FileManifest,
    cipher: Option<&encryption::RepoCipher>,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    if manifest.size as usize > max_bytes {
        return Ok(None);
    }
    let compression: Compression = manifest.compression.parse()?;
    let mut data = Vec::with_capacity(manifest.size as usize);
    for chunk_id in &manifest.chunks {
        let chunk_data = store.get_chunk(chunk_id)?;
        let plaintext = chunk_codec::decode_chunk(chunk_id, &chunk_data, compression, cipher)?;
        if data.len().saturating_add(plaintext.len()) > max_bytes {
            return Ok(None);
        }
        data.extend_from_slice(&plaintext);
    }
    Ok(Some(data))
}

pub fn diff(path: &Path, commit_a: &str, commit_b: Option<&str>, json: bool) -> Result<()> {
    const MAX_TEXT_DIFF_BYTES: usize = 16 * 1024 * 1024;
    crate::metrics::METRICS
        .ops_diff
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "diff", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }

        let store = Store::open(&shard_dir)?;
        let cipher = auth::maybe_load_cipher(&shard_dir)?;

        let cid_b = match commit_b {
            Some(c) => branch::resolve_rev(&shard_dir, c)?,
            None => {
                let (_, head) = branch::resolve_head(&shard_dir)?;
                head.ok_or_else(|| anyhow::anyhow!("no commits yet"))?
            }
        };
        let cid_a = branch::resolve_rev(&shard_dir, commit_a)?;

        let commit1 = load_commit(&store, &cid_a)?;
        let commit2 = load_commit(&store, &cid_b)?;

        let files1 = load_commit_manifests(&store, &commit1)?;
        let files2 = load_commit_manifests(&store, &commit2)?;

        let mut all_names: Vec<&String> = files1.keys().chain(files2.keys()).collect();
        all_names.sort();
        all_names.dedup();

        let mut changes: Vec<serde_json::Value> = Vec::new();
        let mut diff_found = false;

        for name in all_names {
            match (files1.get(name), files2.get(name)) {
                (None, Some(manifest)) => {
                    diff_found = true;
                    match reconstruct_file_bounded(
                        &store,
                        manifest,
                        cipher.as_ref(),
                        MAX_TEXT_DIFF_BYTES,
                    )? {
                        Some(content) => {
                            let text = String::from_utf8_lossy(&content);
                            if json {
                                changes.push(serde_json::json!({
                                    "type": "added",
                                    "file": name,
                                    "lines": text.lines().collect::<Vec<_>>(),
                                }));
                            } else {
                                println!("--- /dev/null");
                                println!("+++ b/{}", name);
                                let lines: Vec<&str> = text.lines().collect();
                                println!("@@ -0,0 +1,{} @@", lines.len());
                                for line in &lines {
                                    println!("+{}", line);
                                }
                            }
                        }
                        None => {
                            if json {
                                changes.push(serde_json::json!({
                                    "type": "added",
                                    "file": name,
                                    "binary_or_large": true,
                                    "size": manifest.size,
                                }));
                            } else {
                                println!(
                                    "Binary/large file added: {} ({} bytes)",
                                    name, manifest.size
                                );
                            }
                        }
                    }
                }
                (Some(manifest), None) => {
                    diff_found = true;
                    match reconstruct_file_bounded(
                        &store,
                        manifest,
                        cipher.as_ref(),
                        MAX_TEXT_DIFF_BYTES,
                    )? {
                        Some(content) => {
                            let text = String::from_utf8_lossy(&content);
                            if json {
                                changes.push(serde_json::json!({
                                    "type": "removed",
                                    "file": name,
                                    "lines": text.lines().collect::<Vec<_>>(),
                                }));
                            } else {
                                println!("--- a/{}", name);
                                println!("+++ /dev/null");
                                let lines: Vec<&str> = text.lines().collect();
                                println!("@@ -1,{} +0,0 @@", lines.len());
                                for line in &lines {
                                    println!("-{}", line);
                                }
                            }
                        }
                        None => {
                            if json {
                                changes.push(serde_json::json!({
                                    "type": "removed",
                                    "file": name,
                                    "binary_or_large": true,
                                    "size": manifest.size,
                                }));
                            } else {
                                println!(
                                    "Binary/large file removed: {} ({} bytes)",
                                    name, manifest.size
                                );
                            }
                        }
                    }
                }
                (Some(ma), Some(mb)) => {
                    if ma.chunks == mb.chunks {
                        continue;
                    }
                    diff_found = true;
                    let ca =
                        reconstruct_file_bounded(&store, ma, cipher.as_ref(), MAX_TEXT_DIFF_BYTES)?;
                    let cb =
                        reconstruct_file_bounded(&store, mb, cipher.as_ref(), MAX_TEXT_DIFF_BYTES)?;
                    match (ca, cb) {
                        (Some(content_a), Some(content_b))
                            if !is_binary_bytes(&content_a) && !is_binary_bytes(&content_b) =>
                        {
                            let text_a = String::from_utf8_lossy(&content_a);
                            let text_b = String::from_utf8_lossy(&content_b);
                            if json {
                                changes.push(serde_json::json!({
                                    "type": "modified",
                                    "file": name,
                                    "old_lines": text_a.lines().collect::<Vec<_>>(),
                                    "new_lines": text_b.lines().collect::<Vec<_>>(),
                                }));
                            } else {
                                let diff = TextDiff::from_lines(text_a.as_ref(), text_b.as_ref());
                                let mut buf: Vec<u8> = Vec::new();
                                diff.unified_diff()
                                    .header(&format!("a/{}", name), &format!("b/{}", name))
                                    .to_writer(&mut buf)
                                    .map_err(|e| anyhow::anyhow!("diff output error: {}", e))?;
                                let output = String::from_utf8_lossy(&buf);
                                for line in output.lines() {
                                    println!("{}", line);
                                }
                            }
                        }
                        _ => {
                            if json {
                                changes.push(serde_json::json!({
                                    "type": "modified",
                                    "file": name,
                                    "binary_or_large": true,
                                    "old_size": ma.size,
                                    "new_size": mb.size,
                                }));
                            } else {
                                println!(
                                    "Binary/large files a/{} ({} bytes) and b/{} ({} bytes) differ",
                                    name, ma.size, name, mb.size
                                );
                            }
                        }
                    }
                }
                (None, None) => {}
            }
        }

        if !diff_found {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(
                        &serde_json::json!({"changes": changes, "message": "no differences"})
                    )?
                );
            } else {
                println!("No differences between the commits.");
            }
            return Ok(());
        }

        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({"changes": changes}))?
            );
        }
        Ok(())
    })
}

const CHECKOUT_JOURNAL_FILE: &str = "checkout_journal.json";

const CHECKOUT_JOURNAL_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum CheckoutPhase {
    Swapping,
    UpdatingHead,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckoutJournalEntry {
    dest_rel: String,
    staged_rel: String,
    backup_rel: Option<String>,
    #[serde(default)]
    backup_blake3: Option<String>,
    #[serde(default)]
    expected_blake3: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckoutJournal {
    tx_id: String,
    previous_head: Option<String>,
    target_branch: Option<String>,
    target_commit_id: String,
    phase: CheckoutPhase,
    entries: Vec<CheckoutJournalEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckoutJournalEnvelope {
    version: u32,
    crc32: u32,
    payload: String,
}

/// Deterministic fault-injection points for testing crash-atomic checkout boundaries.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutFault {
    BackupAt(usize),
    SwapAt(usize),
    HeadUpdate,
    CrashMidSwap(usize),
    CrashBeforeHeadUpdate,
    CorruptBackupBeforeSwapFail(usize),
    HardCrashMidSwap(usize),
    HardCrashBeforeHeadUpdate,
}

fn journal_path(shard_dir: &Path) -> std::path::PathBuf {
    shard_dir.join(CHECKOUT_JOURNAL_FILE)
}

fn write_checkout_journal(shard_dir: &Path, journal: &CheckoutJournal) -> Result<()> {
    let payload = serde_json::to_string(journal)?;
    let envelope = CheckoutJournalEnvelope {
        version: CHECKOUT_JOURNAL_SCHEMA_VERSION,
        crc32: crc32fast::hash(payload.as_bytes()),
        payload,
    };
    let bytes = serde_json::to_vec_pretty(&envelope)?;
    atomic_write(&journal_path(shard_dir), &bytes)?;
    Ok(())
}

fn read_checkout_journal(shard_dir: &Path) -> Result<Option<CheckoutJournal>> {
    let jp = journal_path(shard_dir);
    if !jp.exists() {
        return Ok(None);
    }
    let raw = fs::read(&jp)?;
    let envelope: CheckoutJournalEnvelope = serde_json::from_slice(&raw).map_err(|e| {
        anyhow::anyhow!(
            "corrupted checkout journal '{}': failed to parse CRC32 envelope ({})",
            jp.display(),
            e
        )
    })?;
    if envelope.version != CHECKOUT_JOURNAL_SCHEMA_VERSION {
        anyhow::bail!(
            "unsupported checkout journal schema version {} (expected {})",
            envelope.version,
            CHECKOUT_JOURNAL_SCHEMA_VERSION
        );
    }
    let actual_crc = crc32fast::hash(envelope.payload.as_bytes());
    if actual_crc != envelope.crc32 {
        anyhow::bail!(
            "corrupted checkout journal '{}': CRC32 mismatch (expected {:08x}, got {:08x})",
            jp.display(),
            envelope.crc32,
            actual_crc
        );
    }
    let journal: CheckoutJournal = serde_json::from_str(&envelope.payload).map_err(|e| {
        anyhow::anyhow!(
            "corrupted checkout journal '{}': invalid payload JSON ({})",
            jp.display(),
            e
        )
    })?;
    Ok(Some(journal))
}

fn remove_checkout_journal(shard_dir: &Path) -> Result<()> {
    let jp = journal_path(shard_dir);
    if jp.exists() {
        fs::remove_file(&jp)?;
        crate::fs_util::fsync_dir(shard_dir);
    }
    Ok(())
}

fn sibling_rel_path(dest_rel: &str, sibling_name: &str) -> Result<String> {
    let parts = crate::fs_util::validate_relative_components(dest_rel)?;
    let mut out: Vec<String> = parts[..parts.len() - 1]
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    out.push(sibling_name.to_string());
    Ok(out.join("/"))
}

fn leaf_name(dest_rel: &str) -> String {
    Path::new(dest_rel)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string()
}

fn stage_manifest_to_durable_path(
    store: &Store,
    manifest: &FileManifest,
    pinned: &PinnedRepoDir,
    cipher: Option<&encryption::RepoCipher>,
    tx_id: &str,
    idx: usize,
) -> Result<(String, String)> {
    let _ = crate::fs_util::validate_relative_components(&manifest.name)?;
    let compression = manifest.compression.parse::<Compression>()?;

    let staged_name = format!(".{}.shardtmp.{}.{}", leaf_name(&manifest.name), tx_id, idx);
    let staged_rel = sibling_rel_path(&manifest.name, &staged_name)?;

    let write_res: Result<String> = (|| {
        let file = pinned.create_new(&staged_rel)?;
        let mut writer = BufWriter::new(file);
        let mut hasher = blake3::Hasher::new();
        for chunk_id in &manifest.chunks {
            let stored = store.get_chunk(chunk_id)?;
            let plaintext = chunk_codec::decode_chunk(chunk_id, &stored, compression, cipher)?;
            hasher.update(&plaintext);
            writer.write_all(&plaintext)?;
        }
        writer.flush()?;
        writer.into_inner()?.sync_all()?;
        pinned.fsync_parent(&staged_rel)?;
        Ok(hasher.finalize().to_hex().to_string())
    })();

    match write_res {
        Ok(expected_blake3) => Ok((staged_rel, expected_blake3)),
        Err(e) => {
            let _ = pinned.unlink(&staged_rel);
            Err(e)
        }
    }
}

fn restore_file_idempotent(
    pinned: &PinnedRepoDir,
    backup_rel: &str,
    expected_backup_blake3: Option<&str>,
    dest_rel: &str,
    tx_id: &str,
    idx: usize,
) -> Result<()> {
    if !pinned.exists_no_follow(backup_rel)? {
        anyhow::bail!(
            "backup file '{}' missing during rollback of '{}'",
            backup_rel,
            dest_rel
        );
    }
    let rb_name = format!(".{}.shardrb.{}.{}", leaf_name(dest_rel), tx_id, idx);
    let rb_rel = sibling_rel_path(dest_rel, &rb_name)?;
    // Clean up any leftover rollback temp from an earlier interrupted rollback attempt.
    let _ = pinned.unlink(&rb_rel);

    let actual_hash = match pinned.copy_durable(backup_rel, &rb_rel) {
        Ok(h) => h,
        Err(e) => {
            let _ = pinned.unlink(&rb_rel);
            return Err(e);
        }
    };

    if let Some(expected) = expected_backup_blake3 {
        if actual_hash != expected {
            let _ = pinned.unlink(&rb_rel);
            anyhow::bail!(
                "backup integrity mismatch for '{}' (expected blake3 {}, got {})",
                backup_rel,
                expected,
                actual_hash
            );
        }
    }

    if let Err(e) = pinned.replace_file(&rb_rel, dest_rel) {
        let _ = pinned.unlink(&rb_rel);
        return Err(e);
    }
    Ok(())
}

fn cleanup_journal_artifacts(pinned: &PinnedRepoDir, entries: &[CheckoutJournalEntry]) {
    for entry in entries {
        let _ = pinned.unlink(&entry.staged_rel);
        if let Some(ref bak_rel) = entry.backup_rel {
            let _ = pinned.unlink(bak_rel);
        }
    }
}

/// Roll back all working-tree files and `HEAD` recorded in `journal`.
/// Uses descriptor-pinned idempotent copy-and-replace from integrity-verified backups
/// so a crash mid-rollback can be safely replayed. Returns every rollback error.
fn rollback_checkout_journal(
    pinned: &PinnedRepoDir,
    shard_dir: &Path,
    journal: &CheckoutJournal,
) -> std::result::Result<(), Vec<String>> {
    let mut errors = Vec::new();

    for (idx, entry) in journal.entries.iter().rev().enumerate() {
        match &entry.backup_rel {
            Some(bak_rel) => {
                if let Err(e) = restore_file_idempotent(
                    pinned,
                    bak_rel,
                    entry.backup_blake3.as_deref(),
                    &entry.dest_rel,
                    &journal.tx_id,
                    idx,
                ) {
                    errors.push(format!("restore '{}': {}", entry.dest_rel, e));
                }
            }
            None => {
                if let Err(e) = pinned.unlink(&entry.dest_rel) {
                    errors.push(format!("remove '{}': {}", entry.dest_rel, e));
                }
            }
        }
    }

    let head_path = shard_dir.join("HEAD");
    match &journal.previous_head {
        Some(prev) => {
            if let Err(e) = atomic_write(&head_path, prev.as_bytes()) {
                errors.push(format!("restore HEAD: {}", e));
            }
        }
        None => {
            if head_path.exists() {
                if let Err(e) = fs::remove_file(&head_path) {
                    errors.push(format!("remove HEAD: {}", e));
                }
            }
        }
    }

    if errors.is_empty() {
        cleanup_journal_artifacts(pinned, &journal.entries);
        if let Err(e) = remove_checkout_journal(shard_dir) {
            errors.push(format!("remove checkout journal: {}", e));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Recover an interrupted checkout from `.shard/checkout_journal.json`.
/// - Verifies CRC32 integrity of the journal envelope before acting.
/// - `CheckoutPhase::Swapping`: rolls back all files via descriptor-pinned ops and restores `HEAD`.
/// - `CheckoutPhase::UpdatingHead`: all target files were already swapped and fsynced,
///   so recovery rolls forward by completing the atomic `HEAD` update and cleaning up backups.
pub fn recover_checkout_journal(repo_root: &Path, shard_dir: &Path) -> Result<bool> {
    let Some(journal) = read_checkout_journal(shard_dir)? else {
        return Ok(false);
    };
    let pinned = PinnedRepoDir::open(repo_root)?;

    match journal.phase {
        CheckoutPhase::Swapping => {
            if let Err(rb_errs) = rollback_checkout_journal(&pinned, shard_dir, &journal) {
                return Err(ShardError::CheckoutRollbackFailed {
                    cause: "recovering interrupted checkout (Swapping)".to_string(),
                    rollback_errors: rb_errs.join("; "),
                }
                .into());
            }
            warn!("Recovered interrupted checkout by rolling back working tree and HEAD");
        }
        CheckoutPhase::UpdatingHead => {
            if let Some(ref b) = journal.target_branch {
                branch::set_head_branch(shard_dir, b)?;
            } else {
                branch::set_head_commit(shard_dir, &journal.target_commit_id)?;
            }
            cleanup_journal_artifacts(&pinned, &journal.entries);
            remove_checkout_journal(shard_dir)?;
            warn!(
                "Recovered interrupted checkout by completing HEAD update to {}",
                journal.target_commit_id
            );
        }
    }
    Ok(true)
}

pub fn checkout(path: &Path, target: &str, json: bool) -> Result<()> {
    checkout_with_fault(path, target, json, None)
}

#[doc(hidden)]
pub fn checkout_with_fault(
    path: &Path,
    target: &str,
    json: bool,
    fault: Option<CheckoutFault>,
) -> Result<()> {
    crate::metrics::METRICS
        .ops_checkout
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "checkout", || {
        checkout_unlocked(path, target, json, false, None, fault)
    })
}

/// Crash-atomic checkout of a freshly pulled commit while the caller already holds
/// the repository write lock. Advances the current branch ref if `HEAD` is symbolic,
/// or updates detached `HEAD` directly, inside Phase 6 of the checkout journal.
pub(crate) fn checkout_pulled_commit(path: &Path, commit_id: &str) -> Result<()> {
    let shard_dir = path.join(".shard");
    let previous_branch = branch::resolve_head(&shard_dir)?.0;
    checkout_unlocked(
        path,
        commit_id,
        false,
        true,
        previous_branch.as_deref(),
        None,
    )
}

pub(crate) fn checkout_unlocked(
    path: &Path,
    target: &str,
    json: bool,
    quiet: bool,
    advance_branch: Option<&str>,
    fault: Option<CheckoutFault>,
) -> Result<()> {
    {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }

        // Complete or roll back any interrupted previous checkout before proceeding.
        recover_checkout_journal(path, &shard_dir)?;

        let store = Store::open(&shard_dir)?;
        let cipher = auth::maybe_load_cipher(&shard_dir)?;

        let is_branch = branch::validate_branch_name(target).is_ok()
            && shard_dir.join("refs").join("heads").join(target).is_file();

        let commit_id = if is_branch {
            fs::read_to_string(shard_dir.join("refs").join("heads").join(target))?
                .trim()
                .to_string()
        } else {
            target.to_string()
        };

        let pinned = PinnedRepoDir::open(path)?;

        // Phase 1: Validate commit, manifest hashes, and destination paths BEFORE writing.
        let commit = load_commit(&store, &commit_id)?;
        let mut manifests = Vec::with_capacity(commit.manifests.len());
        for manifest_id in &commit.manifests {
            validate_object_id(manifest_id)?;
            let data = store.get_chunk(manifest_id)?;
            let hash = blake3::hash(&data).to_hex().to_string();
            if hash != *manifest_id {
                anyhow::bail!("Manifest hash mismatch: {}", manifest_id);
            }
            let manifest: FileManifest = metadata::deserialize(&data)?;
            let _ = crate::fs_util::validate_relative_components(&manifest.name)?;
            // Reject symlinks on any existing destination or parent directory up front.
            let _ = pinned.exists_no_follow(&manifest.name)?;
            manifests.push(manifest);
        }
        manifests.sort_by(|a, b| a.name.cmp(&b.name));

        let tx_id = format!(
            "{:x}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            std::process::id()
        );

        // Phase 2: Stage and verify every manifest to durable same-dir temp files via PinnedRepoDir.
        let mut staged: Vec<(String, String, String)> = Vec::with_capacity(manifests.len());
        for (idx, manifest) in manifests.iter().enumerate() {
            if !json && !quiet {
                println!(
                    "Checking out file: {} (compression: {})",
                    manifest.name, manifest.compression
                );
            }
            match stage_manifest_to_durable_path(
                &store,
                manifest,
                &pinned,
                cipher.as_ref(),
                &tx_id,
                idx,
            ) {
                Ok((staged_rel, expected_blake3)) => {
                    staged.push((manifest.name.clone(), staged_rel, expected_blake3));
                }
                Err(e) => {
                    for (_, sr, _) in staged {
                        let _ = pinned.unlink(&sr);
                    }
                    return Err(e);
                }
            }
        }

        // Phase 3: Create descriptor-pinned durable backups (with Blake3 digests) for ALL
        // existing targets BEFORE mutating any working-tree file.
        let mut journal_entries: Vec<CheckoutJournalEntry> = Vec::with_capacity(staged.len());
        let mut created_backups: Vec<String> = Vec::new();

        for (idx, (dest_rel, staged_rel, expected_blake3)) in staged.iter().enumerate() {
            let backup_res: Result<Option<(String, String)>> = (|| {
                if matches!(fault, Some(CheckoutFault::BackupAt(fi)) if fi == idx) {
                    anyhow::bail!("injected backup failure at index {}", idx);
                }
                if pinned.exists_no_follow(dest_rel)? {
                    let bak_name = format!(".{}.shardbak.{}.{}", leaf_name(dest_rel), tx_id, idx);
                    let bak_rel = sibling_rel_path(dest_rel, &bak_name)?;
                    let bak_hash = pinned.copy_durable(dest_rel, &bak_rel)?;
                    created_backups.push(bak_rel.clone());
                    Ok(Some((bak_rel, bak_hash)))
                } else {
                    Ok(None)
                }
            })();

            match backup_res {
                Ok(backup_opt) => {
                    let (backup_rel, backup_blake3) = match backup_opt {
                        Some((r, h)) => (Some(r), Some(h)),
                        None => (None, None),
                    };
                    journal_entries.push(CheckoutJournalEntry {
                        dest_rel: dest_rel.clone(),
                        staged_rel: staged_rel.clone(),
                        backup_rel,
                        backup_blake3,
                        expected_blake3: Some(expected_blake3.clone()),
                    });
                }
                Err(e) => {
                    for bp in created_backups {
                        let _ = pinned.unlink(&bp);
                    }
                    for (_, sr, _) in &staged {
                        let _ = pinned.unlink(sr);
                    }
                    return Err(e);
                }
            }
        }

        // Phase 4: Persist CRC32-checked durable checkout journal BEFORE overwriting any target file.
        let previous_head = fs::read_to_string(shard_dir.join("HEAD")).ok();
        let mut journal = CheckoutJournal {
            tx_id,
            previous_head,
            target_branch: if is_branch {
                Some(target.to_string())
            } else {
                None
            },
            target_commit_id: commit_id.clone(),
            phase: CheckoutPhase::Swapping,
            entries: journal_entries,
        };
        if let Err(e) = write_checkout_journal(&shard_dir, &journal) {
            cleanup_journal_artifacts(&pinned, &journal.entries);
            return Err(e);
        }

        // Phase 5: Swap all staged files into place via descriptor-pinned renameat + fsync.
        let mut files = Vec::with_capacity(staged.len());
        for (idx, (dest_rel, staged_rel, _)) in staged.iter().enumerate() {
            if matches!(fault, Some(CheckoutFault::HardCrashMidSwap(fi)) if fi == idx) {
                std::process::exit(137);
            }
            if matches!(fault, Some(CheckoutFault::CrashMidSwap(fi)) if fi == idx) {
                anyhow::bail!("simulated crash mid-swap at index {}", idx);
            }
            if matches!(fault, Some(CheckoutFault::CorruptBackupBeforeSwapFail(fi)) if fi == idx) {
                if let Some(ref bak_rel) = journal.entries[0].backup_rel {
                    let _ = pinned.unlink(bak_rel);
                }
                let cause = format!("injected swap failure at index {}", idx);
                return match rollback_checkout_journal(&pinned, &shard_dir, &journal) {
                    Ok(()) => Err(anyhow::anyhow!("{}", cause)),
                    Err(rb_errs) => Err(ShardError::CheckoutRollbackFailed {
                        cause,
                        rollback_errors: rb_errs.join("; "),
                    }
                    .into()),
                };
            }

            let swap_res: Result<()> = if matches!(fault, Some(CheckoutFault::SwapAt(fi)) if fi == idx)
            {
                Err(anyhow::anyhow!("injected swap failure at index {}", idx))
            } else {
                pinned.replace_file(staged_rel, dest_rel)
            };

            if let Err(err) = swap_res {
                let cause = err.to_string();
                return match rollback_checkout_journal(&pinned, &shard_dir, &journal) {
                    Ok(()) => Err(err),
                    Err(rb_errs) => Err(ShardError::CheckoutRollbackFailed {
                        cause,
                        rollback_errors: rb_errs.join("; "),
                    }
                    .into()),
                };
            }

            if !json && !quiet {
                println!("  -> {}", dest_rel);
            }
            files.push(dest_rel.clone());
        }

        // Phase 6: Transition journal to UpdatingHead and commit HEAD atomically.
        journal.phase = CheckoutPhase::UpdatingHead;
        if let Err(err) = write_checkout_journal(&shard_dir, &journal) {
            let cause = err.to_string();
            return match rollback_checkout_journal(&pinned, &shard_dir, &journal) {
                Ok(()) => Err(err),
                Err(rb_errs) => Err(ShardError::CheckoutRollbackFailed {
                    cause,
                    rollback_errors: rb_errs.join("; "),
                }
                .into()),
            };
        }

        if matches!(fault, Some(CheckoutFault::HardCrashBeforeHeadUpdate)) {
            std::process::exit(137);
        }
        if matches!(fault, Some(CheckoutFault::CrashBeforeHeadUpdate)) {
            anyhow::bail!("simulated crash before HEAD update");
        }

        let head_res: Result<()> = if matches!(fault, Some(CheckoutFault::HeadUpdate)) {
            Err(anyhow::anyhow!("injected HEAD update failure"))
        } else if let Some(branch_name) = advance_branch {
            branch::update_branch_ref(&shard_dir, branch_name, &commit_id)
                .and_then(|()| branch::set_head_branch(&shard_dir, branch_name))
        } else if is_branch {
            branch::set_head_branch(&shard_dir, target)
        } else {
            branch::set_head_commit(&shard_dir, &commit_id)
        };

        if let Err(err) = head_res {
            let cause = err.to_string();
            return match rollback_checkout_journal(&pinned, &shard_dir, &journal) {
                Ok(()) => Err(err),
                Err(rb_errs) => Err(ShardError::CheckoutRollbackFailed {
                    cause,
                    rollback_errors: rb_errs.join("; "),
                }
                .into()),
            };
        }

        // Phase 7: Checkout succeeded durably; remove backups and journal.
        cleanup_journal_artifacts(&pinned, &journal.entries);
        remove_checkout_journal(&shard_dir)?;

        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "commit_id": commit_id,
                    "files": files,
                }))?
            );
        } else if !quiet {
            println!("Checkout complete.");
        }
        Ok(())
    }
}

/// Lightweight locked snapshot of repository branch, HEAD, and staged paths.
#[derive(Debug, Clone, Serialize)]
pub struct StatusSnapshot {
    pub current_branch: Option<String>,
    pub head: Option<String>,
    pub staged: Vec<String>,
}

/// Read branch, HEAD, and staged index entries under a shared repository read lock.
pub fn status_snapshot(path: &Path) -> Result<StatusSnapshot> {
    crate::with_read_op(path, "status_snapshot", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let config = crate::load_config(&shard_dir)?;
        let fmt = MetadataFormat::from_config(&config);
        let (current_branch, head) = branch::resolve_head(&shard_dir)?;
        let index = Index::load(&shard_dir.join("index"), &fmt)?;
        let mut staged: Vec<String> = index.files.keys().cloned().collect();
        staged.sort();
        Ok(StatusSnapshot {
            current_branch,
            head,
            staged,
        })
    })
}

pub fn status(path: &Path, json: bool, porcelain: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_status
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "status", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }

        let config = crate::load_config(&shard_dir)?;
        let fmt = MetadataFormat::from_config(&config);
        let chunker_mode = chunker::ChunkerMode::from_config(&config);

        let (current_branch, head_commit) = branch::resolve_head(&shard_dir)?;
        let commit_id = head_commit.clone();
        if !json && !porcelain {
            if let Some(ref cid) = commit_id {
                if let Some(ref branch) = current_branch {
                    println!("On branch: {}", branch);
                } else {
                    println!("HEAD detached at {}", cid);
                }
            } else {
                println!("No commits yet.");
            }
        }

        let index = Index::load(&shard_dir.join("index"), &fmt)?;
        let mut staged: Vec<String> = index.files.keys().cloned().collect();
        staged.sort();
        if !json && !porcelain {
            if staged.is_empty() {
                println!("Nothing staged.");
            } else {
                println!("\nStaged files:");
                for name in &staged {
                    println!("  {} (to be committed)", name);
                }
            }
        }

        let store = Store::open(&shard_dir)?;
        let mut deleted = Vec::new();
        let mut modified = Vec::new();
        let tracked_names: HashSet<String> = if let Some(head) = &commit_id {
            let mut names = HashSet::new();
            if let Ok(commit) = load_commit(&store, head) {
                for manifest_id in &commit.manifests {
                    if let Ok(data) = store.get_chunk(manifest_id) {
                        if let Ok(manifest) = metadata::deserialize::<FileManifest>(&data) {
                            let file_path = path.join(&manifest.name);
                            if !file_path.exists() {
                                if !index.removed.contains(&manifest.name) {
                                    deleted.push(manifest.name.clone());
                                }
                            } else if !index.files.contains_key(&manifest.name)
                                && !index.removed.contains(&manifest.name)
                                && is_tracked_file_modified(&file_path, &manifest, &chunker_mode)
                            {
                                modified.push(manifest.name.clone());
                            }
                            names.insert(manifest.name);
                        }
                    }
                }
            }
            names
        } else {
            HashSet::new()
        };
        deleted.sort();
        modified.sort();

        if !json && !porcelain && !modified.is_empty() {
            println!("\nModified files:");
            for name in &modified {
                println!("  {} (modified)", name);
            }
        }

        if !json && !porcelain && !deleted.is_empty() {
            println!("\nDeleted files:");
            for name in &deleted {
                println!("  {} (deleted)", name);
            }
        }

        let mut untracked = Vec::new();
        let include_hidden = config
            .get("hidden_files_enabled")
            .map(|s| s.as_str() == "true")
            .unwrap_or(false);

        let mut builder = ignore::WalkBuilder::new(path);
        builder.hidden(!include_hidden);
        builder.add_custom_ignore_filename(".shardignore");

        for entry in builder.build().filter_map(|e| e.ok()) {
            if entry.depth() > 0 && entry.file_type().is_some_and(|ft| ft.is_file()) {
                let rel_path = entry.path().strip_prefix(path).unwrap_or(entry.path());
                let name = rel_path
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");

                let is_internal = rel_path.components().any(|c| {
                    let seg = c.as_os_str().to_string_lossy();
                    seg == ".shard" || seg == ".git" || seg == ".shard.lock"
                });

                if !is_internal
                    && !index.files.contains_key(&name)
                    && !tracked_names.contains(&name)
                {
                    untracked.push(name);
                }
            }
        }
        untracked.sort();

        if !json && !porcelain && !untracked.is_empty() {
            println!("\nUntracked files:");
            for name in &untracked {
                println!("  {}", name);
            }
        }

        if porcelain {
            for name in &staged {
                println!("A  {}", name);
            }
            for name in &index.removed {
                println!("D  {}", name);
            }
            for name in &modified {
                println!(" M {}", name);
            }
            for name in &deleted {
                println!(" D {}", name);
            }
            for name in &untracked {
                println!("?? {}", name);
            }
            return Ok(());
        }

        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "commit": commit_id,
                    "staged": staged,
                    "staged_removed": index.removed,
                    "modified": modified,
                    "deleted": deleted,
                    "untracked": untracked,
                }))?
            );
        }
        Ok(())
    })
}

/// Sniff whether a byte slice is binary (contains NUL byte or invalid UTF-8 in the first 8 KiB).
fn is_binary_bytes(data: &[u8]) -> bool {
    let sample = &data[..data.len().min(8192)];
    if sample.contains(&0) {
        return true;
    }
    match std::str::from_utf8(sample) {
        Ok(_) => false,
        Err(e) => e.error_len().is_some(),
    }
}

/// Detect whether a tracked file in the working tree differs from its committed manifest.
/// Fast path checks file size; for same-size files verifies BLAKE3 hashes (single-pass for
/// single-chunk files, streaming through the repo chunker with early exit for multi-chunk files).
fn is_tracked_file_modified(
    file_path: &Path,
    manifest: &FileManifest,
    chunker_mode: &chunker::ChunkerMode,
) -> bool {
    let Ok(meta) = fs::metadata(file_path) else {
        return false;
    };
    if meta.len() != manifest.size {
        return true;
    }
    if manifest.chunks.len() == 1 && meta.len() <= 64 * 1024 * 1024 {
        if let Ok(mut f) = fs::File::open(file_path) {
            let mut hasher = blake3::Hasher::new();
            if std::io::copy(&mut f, &mut hasher).is_ok() {
                return hasher.finalize().to_hex().as_str() != manifest.chunks[0].as_str();
            }
        }
    } else if manifest.chunks.len() > 1 {
        if let Ok(f) = fs::File::open(file_path) {
            let mut chunker = match chunker_mode {
                chunker::ChunkerMode::Fixed { chunk_size } => {
                    chunker::Chunker::new_fixed(Box::new(f), *chunk_size)
                }
                chunker::ChunkerMode::FastCdc { min, avg, max } => {
                    chunker::Chunker::new_fastcdc(Box::new(f), *min, *avg, *max)
                }
            };
            let mut idx = 0usize;
            loop {
                match chunker.next_chunk() {
                    Ok(Some(chunk)) => {
                        let expected = match manifest.chunks.get(idx) {
                            Some(h) => h.as_str(),
                            None => return true,
                        };
                        if chunk.hash.to_hex().as_str() != expected {
                            return true;
                        }
                        idx += 1;
                    }
                    Ok(None) => return idx != manifest.chunks.len(),
                    Err(_) => return false,
                }
            }
        }
    }
    false
}

/// Stage removal of a tracked file (`shard rm <path>`), removing it from the working tree
/// if present and recording it in `Index.removed` for the next commit.
pub fn rm(path: &Path, target: &Path, json: bool) -> Result<()> {
    crate::with_write_op(path, "rm", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let config = crate::load_config(&shard_dir)?;
        let fmt = MetadataFormat::from_config(&config);
        let rel = normalize_repo_target(path, target)?;
        let full = safe_repo_join(path, &rel)?;

        let mut index = Index::load(&shard_dir.join("index"), &fmt)?;
        let is_staged = index.files.contains_key(&rel);
        let is_tracked = if let Some(head_id) = branch::resolve_head(&shard_dir)?.1 {
            let store = Store::open(&shard_dir)?;
            load_commit(&store, &head_id)
                .map(|c| {
                    c.manifests.iter().any(|mid| {
                        store
                            .get_chunk(mid)
                            .ok()
                            .and_then(|d| metadata::deserialize::<FileManifest>(&d).ok())
                            .is_some_and(|m| m.name == rel)
                    })
                })
                .unwrap_or(false)
        } else {
            false
        };
        if !is_staged && !is_tracked {
            anyhow::bail!("path '{}' is not tracked or staged", rel);
        }

        index.files.remove(&rel);
        if is_tracked && !index.removed.contains(&rel) {
            index.removed.push(rel.clone());
        }
        index.save(&shard_dir.join("index"), &fmt)?;

        if full.is_file() {
            fs::remove_file(&full)?;
        }
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({ "removed": rel }))?
            );
        } else {
            println!("Removed '{}'", rel);
        }
        Ok(())
    })
}

/// Unstage a file from the index (`shard unstage <path>`), clearing both staged adds and removals.
pub fn unstage(path: &Path, target: &Path, json: bool) -> Result<()> {
    crate::with_write_op(path, "unstage", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let config = crate::load_config(&shard_dir)?;
        let fmt = MetadataFormat::from_config(&config);
        let rel = normalize_repo_target(path, target)?;
        let mut index = Index::load(&shard_dir.join("index"), &fmt)?;
        let was_staged = index.files.remove(&rel).is_some();
        let before = index.removed.len();
        index.removed.retain(|r| r != &rel);
        let was_removed = index.removed.len() != before;
        if !was_staged && !was_removed {
            anyhow::bail!("'{}' is not staged", rel);
        }
        index.save(&shard_dir.join("index"), &fmt)?;
        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({ "unstaged": rel }))?
            );
        } else {
            println!("Unstaged '{}'", rel);
        }
        Ok(())
    })
}

fn normalize_repo_target(repo_root: &Path, target: &Path) -> Result<String> {
    if target.is_absolute() {
        let rel = target.strip_prefix(repo_root).map_err(|_| {
            anyhow::anyhow!("path '{}' is outside repository root", target.display())
        })?;
        let s = rel.to_string_lossy().replace('\\', "/");
        crate::fs_util::validate_relative_components(&s)?;
        return Ok(s);
    }
    let s = target.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        anyhow::bail!("path cannot be empty");
    }
    crate::fs_util::validate_relative_components(&s)?;
    Ok(s)
}

pub fn config_get(path: &Path, key: Option<&str>) -> Result<()> {
    crate::metrics::METRICS
        .ops_config
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "config_get", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let config = crate::load_config(&shard_dir)?;
        if let Some(key) = key {
            match config.get(key) {
                Some(value) => println!("{} = {}", key, value),
                None => anyhow::bail!("config key not found: {}", key),
            }
        } else {
            for (k, v) in &config {
                println!("{} = {}", k, v);
            }
        }
        Ok(())
    })
}

pub fn config_set(path: &Path, key: &str, value: &str) -> Result<()> {
    crate::metrics::METRICS
        .ops_config
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "config_set", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let mut config = crate::load_config_file_only(&shard_dir)?;
        config.insert(key.to_string(), value.to_string());
        let errors = config::validate_config(&config);
        if !errors.is_empty() {
            return Err(ShardError::InvalidConfig(errors.join("; ")).into());
        }
        crate::save_config(&shard_dir, &config)?;
        println!("{} = {}", key, value);
        Ok(())
    })
}

pub fn tag_add(path: &Path, name: &str, commit_id: &str) -> Result<()> {
    crate::metrics::METRICS
        .ops_tag
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "tag_add", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let store = Store::open(&shard_dir)?;
        load_commit(&store, commit_id)?;
        let mut tags = crate::load_tags(&shard_dir)?;
        tags.insert(name.to_string(), commit_id.to_string());
        crate::save_tags(&shard_dir, &tags)?;
        println!("Tagged '{}' -> {}", name, commit_id);
        Ok(())
    })
}

pub fn tag_list(path: &Path) -> Result<()> {
    crate::metrics::METRICS
        .ops_tag
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "tag_list", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let tags = crate::load_tags(&shard_dir)?;
        if tags.is_empty() {
            println!("No tags.");
        } else {
            for (name, commit_id) in &tags {
                println!("{} -> {}", name, commit_id);
            }
        }
        Ok(())
    })
}

pub fn branch_create(path: &Path, name: &str, commit_id: Option<&str>) -> Result<()> {
    crate::with_write_op(path, "branch_create", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        branch::validate_branch_name(name)?;
        let id = match commit_id {
            Some(cid) => cid.to_string(),
            None => {
                let (_, head) = branch::resolve_head(&shard_dir)?;
                head.ok_or_else(|| anyhow::anyhow!("No commits yet — cannot create branch"))?
            }
        };
        let store = Store::open(&shard_dir)?;
        load_commit(&store, &id)?;
        branch::create_branch(&shard_dir, name, &id)
    })
}

pub fn branch_delete(path: &Path, name: &str) -> Result<()> {
    crate::with_write_op(path, "branch_delete", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        branch::delete_branch(&shard_dir, name)
    })
}

pub fn branch_list(path: &Path) -> Result<()> {
    crate::with_read_op(path, "branch_list", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let (current, branches) = branch::list_branches(&shard_dir)?;
        if branches.is_empty() {
            println!("No branches.");
            return Ok(());
        }
        for (name, commit_id) in &branches {
            let prefix = if current.as_deref() == Some(name) {
                "* "
            } else {
                "  "
            };
            println!(
                "{}{} ({})",
                prefix,
                name,
                &commit_id[..8.min(commit_id.len())]
            );
        }
        Ok(())
    })
}

fn load_commit_manifests(store: &Store, commit: &Commit) -> Result<HashMap<String, FileManifest>> {
    let mut files = HashMap::new();
    for mid in &commit.manifests {
        let data = store.get_chunk(mid)?;
        let m: FileManifest = metadata::deserialize(&data)?;
        files.insert(m.name.clone(), m);
    }
    Ok(files)
}

/// Find the Lowest Common Ancestor (merge base) of two commits in the DAG via BFS.
fn find_merge_base(store: &Store, commit_a: &str, commit_b: &str) -> Result<Option<String>> {
    let mut ancestors_a = HashSet::new();
    let mut queue_a = VecDeque::from([commit_a.to_string()]);
    while let Some(cid) = queue_a.pop_front() {
        if !ancestors_a.insert(cid.clone()) {
            continue;
        }
        if let Ok(c) = load_commit(store, &cid) {
            for p in c.parents {
                queue_a.push_back(p);
            }
        }
    }

    let mut visited_b = HashSet::new();
    let mut queue_b = VecDeque::from([commit_b.to_string()]);
    while let Some(cid) = queue_b.pop_front() {
        if !visited_b.insert(cid.clone()) {
            continue;
        }
        if ancestors_a.contains(&cid) {
            return Ok(Some(cid));
        }
        if let Ok(c) = load_commit(store, &cid) {
            for p in c.parents {
                queue_b.push_back(p);
            }
        }
    }
    Ok(None)
}

fn manifest_content_eq(a: &FileManifest, b: &FileManifest) -> bool {
    a.chunks == b.chunks && a.size == b.size
}

/// Perform an LCA-based 3-way merge of `branch` into current HEAD.
/// Preserves complete `FileManifest` metadata (compression, size, content_type, merkle_root)
/// and fails loudly on merge conflicts instead of silently clobbering files.
pub fn merge(path: &Path, branch: &str, message: &str, author: &str, json: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_merge
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "merge", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }

        let store = Store::open(&shard_dir)?;
        let config = crate::load_config(&shard_dir)?;
        let fmt = MetadataFormat::from_config(&config);

        let (current_branch, current_id) = branch::resolve_head(&shard_dir)?;
        let current_id =
            current_id.ok_or_else(|| anyhow::anyhow!("No commits yet — nothing to merge into"))?;

        let source_id = branch::resolve_rev(&shard_dir, branch)?;
        if source_id == current_id {
            anyhow::bail!("Already up to date — source is the same commit as HEAD");
        }

        let current_commit = load_commit(&store, &current_id)?;
        let source_commit = load_commit(&store, &source_id)?;
        let base_id = find_merge_base(&store, &current_id, &source_id)?;

        let base_files = match base_id {
            Some(ref bid) => {
                let base_commit = load_commit(&store, bid)?;
                load_commit_manifests(&store, &base_commit)?
            }
            None => HashMap::new(),
        };
        let ours_files = load_commit_manifests(&store, &current_commit)?;
        let theirs_files = load_commit_manifests(&store, &source_commit)?;

        let mut all_paths: Vec<String> = base_files
            .keys()
            .chain(ours_files.keys())
            .chain(theirs_files.keys())
            .cloned()
            .collect();
        all_paths.sort();
        all_paths.dedup();

        let mut merged_manifests: BTreeMap<String, FileManifest> = BTreeMap::new();
        let mut conflicts: Vec<String> = Vec::new();

        for name in all_paths {
            let base = base_files.get(&name);
            let ours = ours_files.get(&name);
            let theirs = theirs_files.get(&name);

            match (base, ours, theirs) {
                // Both sides agree
                (_, Some(o), Some(t)) if manifest_content_eq(o, t) => {
                    merged_manifests.insert(name, o.clone());
                }
                (_, None, None) => {}
                // Ours unchanged from base -> take theirs
                (Some(b), Some(o), Some(t)) if manifest_content_eq(b, o) => {
                    merged_manifests.insert(name, t.clone());
                }
                (Some(b), Some(o), None) if manifest_content_eq(b, o) => {
                    // Deleted on theirs, unchanged on ours -> delete
                }
                (None, None, Some(t)) => {
                    // Added on theirs only
                    merged_manifests.insert(name, t.clone());
                }
                // Theirs unchanged from base -> keep ours
                (Some(b), Some(o), Some(t)) if manifest_content_eq(b, t) => {
                    merged_manifests.insert(name, o.clone());
                }
                (Some(b), None, Some(t)) if manifest_content_eq(b, t) => {
                    // Deleted on ours, unchanged on theirs -> delete
                }
                (None, Some(o), None) => {
                    // Added on ours only
                    merged_manifests.insert(name, o.clone());
                }
                // Both sides diverged -> conflict!
                _ => {
                    conflicts.push(name);
                }
            }
        }

        if !conflicts.is_empty() {
            return Err(ShardError::MergeConflict {
                count: conflicts.len(),
                files: conflicts.join(", "),
            }
            .into());
        }

        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let keys = auth::load_keypair(&shard_dir)?;
        let signing_key = keys.signing_key;
        let mut merged_manifest_ids = Vec::with_capacity(merged_manifests.len());

        for mut manifest in merged_manifests.into_values() {
            // Preserve compression, size, content_type, chunks, merkle_root from the source manifest!
            if manifest.merkle_root.is_none() {
                manifest.merkle_root = Some(FileManifest::merkle_root(&manifest.chunks));
            }
            manifest.created_by = Some(author.to_string());
            manifest.created_at = Some(timestamp);
            manifest.signature = None;

            let canonical = metadata::serialize_for_signing(&manifest)?;
            let sig = signing_key.sign(&canonical);
            manifest.signature = Some(hex::encode(sig.to_bytes()));

            let encoded = metadata::serialize(&manifest, &fmt)?;
            let hash = blake3::hash(&encoded);
            store.put_chunk(&Chunk {
                hash,
                data: encoded,
                offset: 0,
            })?;
            merged_manifest_ids.push(hash.to_hex().to_string());
        }
        merged_manifest_ids.sort();

        let public_key_hex = hex::encode(keys.verifying_key.to_bytes());
        let key_id = keychain::get_current_key_id(&shard_dir.join("keys")).ok();
        let parents = vec![current_id.clone(), source_id.clone()];
        let mut commit = Commit {
            commit_id: String::new(),
            parents,
            manifests: merged_manifest_ids,
            author: author.to_string(),
            message: message.to_string(),
            timestamp,
            public_key: Some(public_key_hex),
            signature: None,
            key_id,
        };

        let json_unsigned = metadata::serialize_for_signing(&commit)?;
        let signature = signing_key.sign(&json_unsigned);
        commit.signature = Some(hex::encode(signature.to_bytes()));

        let encoded = metadata::serialize(&commit, &fmt)?;
        let hash = blake3::hash(&encoded);
        store.put_chunk(&Chunk {
            hash,
            data: encoded,
            offset: 0,
        })?;
        store.flush()?;

        let merge_commit_id = hash.to_hex().to_string();
        if has_dag_cycle(&store, &commit.parents, &merge_commit_id)? {
            anyhow::bail!(
                "Cycle detected in merge: commit {} is already an ancestor of one or more parents",
                merge_commit_id
            );
        }

        if let Some(ref branch_name) = current_branch {
            branch::update_branch_ref(&shard_dir, branch_name, &merge_commit_id)?;
            branch::set_head_branch(&shard_dir, branch_name)?;
        } else {
            branch::set_head_commit(&shard_dir, &merge_commit_id)?;
        }

        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "commit_id": merge_commit_id,
                    "message": message,
                }))?
            );
        } else {
            println!("Merge commit {} ({})", merge_commit_id, message);
        }
        Ok(())
    })
}

/// Remove unreachable objects — delegates directly to `gc::gc()` so there is a single
/// crash-safe, locked, fail-closed GC implementation.
pub fn prune(path: &Path, json: bool) -> Result<()> {
    gc::gc(path, json)
}

/// Rotate the signing key: generates a new ed25519 keypair, archives the old
/// one, and persists a signed rotation record. Supports passphrase-encrypted keys.
pub fn key_rotate(path: &Path) -> Result<()> {
    crate::metrics::METRICS
        .ops_key_rotate
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_write_op(path, "key_rotate", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let keys_dir = shard_dir.join("keys");
        let pass = auth::get_passphrase();
        let pass_str = pass.as_deref().map(|s| s.as_str()).unwrap_or("");
        let rotation = keychain::rotate_signing_key_with_passphrase(&keys_dir, pass_str)?;

        let store = Store::open(&shard_dir)?;
        let rotations = keychain::load_rotations(&keys_dir)?;
        for rot in &rotations {
            let rj = serde_json::to_vec(rot)?;
            let rh = blake3::hash(&rj);
            if !store.has_chunk(rh.to_hex().as_ref()) {
                store.put_chunk(&Chunk {
                    hash: rh,
                    data: rj,
                    offset: 0,
                })?;
            }
        }
        store.flush()?;

        println!(
            "Key rotated: {} -> {}",
            rotation.old_key_id, rotation.new_key_id
        );
        println!("Rotation record: {} (stored in DAG)", rotation.rotation_id);
        Ok(())
    })
}

/// List all keys in the keychain with their validity info.
pub fn key_list(path: &Path, json: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_key_list
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "key_list", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let keys_dir = shard_dir.join("keys");
        let records = keychain::load_records(&keys_dir)?;
        let current_id = keychain::get_current_key_id(&keys_dir)?;

        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "current": current_id,
                    "records": &records,
                }))?
            );
        } else {
            println!("Current key: {}", current_id);
            println!("Key history:");
            for record in &records {
                let marker = if record.key_id == current_id {
                    " (active)"
                } else {
                    ""
                };
                println!(
                    "  {}  created_at={}{}",
                    record.key_id, record.created_at, marker
                );
                if let Some(prev) = &record.previous_key_id {
                    println!("    previous: {}", prev);
                }
            }
        }
        Ok(())
    })
}

/// Verify the integrity of the keychain: check every rotation's signature.
/// Returns `Err` on verification failure in BOTH plain and `--json` modes so CLI exit code is non-zero.
pub fn key_verify(path: &Path, json: bool) -> Result<()> {
    crate::metrics::METRICS
        .ops_key_verify
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    crate::with_read_op(path, "key_verify", || {
        let shard_dir = path.join(".shard");
        if !shard_dir.exists() {
            return Err(ShardError::NotARepo.into());
        }
        let keys_dir = shard_dir.join("keys");
        let errors = keychain::verify_keychain(&keys_dir)?;

        if json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "verified": errors.is_empty(),
                    "errors": errors,
                }))?
            );
            if !errors.is_empty() {
                anyhow::bail!("Keychain verification failed ({} errors).", errors.len());
            }
        } else if errors.is_empty() {
            println!("Keychain verification successful.");
        } else {
            for err in &errors {
                error!("Keychain error: {}", err);
            }
            anyhow::bail!("Keychain verification failed ({} errors).", errors.len());
        }
        Ok(())
    })
}

/// Atomically persist `config.json`.
pub(crate) fn write_config_atomic(
    shard_dir: &Path,
    config: &BTreeMap<String, String>,
) -> Result<()> {
    let fmt = MetadataFormat::from_config(config);
    let data = metadata::serialize(config, &fmt)?;
    atomic_write(&shard_dir.join("config.json"), &data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_detects_same_size_edit_in_multi_chunk_file() {
        let temp = tempfile::tempdir().unwrap();
        let chunk_size = 1024u64;
        init(
            temp.path(),
            "flat",
            "none",
            "fixed",
            Some(chunk_size),
            false,
            false,
        )
        .unwrap();

        let file_path = temp.path().join("multi.bin");
        let original = vec![0x41u8; (chunk_size as usize) * 3 + 17];
        fs::write(&file_path, &original).unwrap();

        add(temp.path(), &file_path, false).unwrap();
        commit(temp.path(), "initial", "tester", false).unwrap();

        let shard_dir = temp.path().join(".shard");
        let config = crate::load_config(&shard_dir).unwrap();
        let chunker_mode = chunker::ChunkerMode::from_config(&config);
        let store = Store::open(&shard_dir).unwrap();
        let head = branch::resolve_head(&shard_dir).unwrap().1.unwrap();
        let head_commit = load_commit(&store, &head).unwrap();
        let manifest_data = store.get_chunk(&head_commit.manifests[0]).unwrap();
        let manifest: FileManifest = metadata::deserialize(&manifest_data).unwrap();
        assert!(manifest.chunks.len() > 1);

        // Unchanged file must not be reported modified.
        assert!(!is_tracked_file_modified(
            &file_path,
            &manifest,
            &chunker_mode
        ));

        // Flip 1 byte in the second chunk while preserving total file size.
        let mut flipped = original;
        flipped[chunk_size as usize + 5] ^= 0x01;
        assert_eq!(flipped.len(), manifest.size as usize);
        fs::write(&file_path, &flipped).unwrap();

        assert!(is_tracked_file_modified(
            &file_path,
            &manifest,
            &chunker_mode
        ));
    }
}
