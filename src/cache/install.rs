use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::PathBuf;

use tokio::fs;

use crate::cache::io::{
    DigestAlgorithm, cleanup_prepared, hash_file_with, internal, is_timestamp_fresh, lock_objects,
    object_path, recorded_file_path, relative_file_path, remove_empty_parents,
    remove_file_if_exists,
};
use crate::cache::types::PreparedFile;
use crate::cache::{CacheFailure, RemovalStats};
use crate::db::{ArtifactRecord, NegativeCacheEntry};

/// Files selected for removal during one collection pass. The plan is built
/// without the lifecycle lock and applied once that lock is held.
struct ObjectCollection {
    legacy_files: Vec<PathBuf>,
    orphan_objects: Vec<PathBuf>,
}

impl ObjectCollection {
    fn is_empty(&self) -> bool {
        self.legacy_files.is_empty() && self.orphan_objects.is_empty()
    }
}

impl crate::cache::CacheManager {
    pub(crate) async fn install_bundle(
        &self,
        files: Vec<PreparedFile>,
    ) -> Result<(), CacheFailure> {
        self.install_bundle_checked(files, None).await.map(|_| ())
    }

    pub(crate) async fn install_bundle_checked(
        &self,
        files: Vec<PreparedFile>,
        source: Option<&ArtifactRecord>,
    ) -> Result<bool, CacheFailure> {
        let cache = self.clone();
        let source = source.cloned();
        // Once staging starts, finish the publication even if the requesting
        // HTTP task is canceled. SQLite workers may outlive an awaited future.
        tokio::spawn(async move {
            let result = cache.install_bundle_inner(&files, source.as_ref()).await;
            if result.is_err() {
                cleanup_prepared(&files).await;
            }
            result
        })
        .await
        .map_err(internal)?
    }

    async fn install_bundle_inner(
        &self,
        files: &[PreparedFile],
        source: Option<&ArtifactRecord>,
    ) -> Result<bool, CacheFailure> {
        // Wait for the cross-process publication lock before taking the
        // lifecycle lock, so a cache hit is never blocked by another process.
        let publication_lock = lock_objects(&self.inner.storage.root).await?;
        let lifecycle = self.inner.lifecycle.write().await;
        if let Some(source) = source {
            let current = self
                .inner
                .database
                .get(&source.path)
                .await
                .map_err(internal)?;
            if current.is_none_or(|current| current.sha256 != source.sha256) {
                cleanup_prepared(files).await;
                return Ok(false);
            }
        }
        let objects = self.inner.storage.root.join(".maven-haste/objects");
        fs::create_dir_all(&objects).await.map_err(internal)?;
        let mut conflicts = Vec::new();
        if !self.inner.case_sensitive {
            for file in files {
                conflicts.extend(
                    self.inner
                        .database
                        .case_conflicts(&file.relative)
                        .await
                        .map_err(internal)?,
                );
            }
            conflicts.sort();
            conflicts.dedup();
        }

        for file in files {
            let hash = file
                .record
                .sha256
                .as_deref()
                .ok_or_else(|| CacheFailure::Internal("prepared file has no SHA-256".into()))?;
            let final_path = object_path(&self.inner.storage.root, hash).ok_or_else(|| {
                CacheFailure::Internal("prepared file has invalid SHA-256".into())
            })?;
            // Existing objects are reusable only if their actual bytes still
            // match. Never overwrite a valid object held by an old response.
            if hash_file_with(&final_path, DigestAlgorithm::Sha256)
                .await
                .is_ok_and(|(size, actual)| {
                    actual == hash && size == file.record.file_size.max(0) as u64
                })
            {
                remove_file_if_exists(&file.temporary)
                    .await
                    .map_err(internal)?;
                continue;
            }
            fs::rename(&file.temporary, &final_path)
                .await
                .map_err(|error| {
                    CacheFailure::Internal(format!(
                        "failed to atomically install {}: {error}",
                        final_path.display()
                    ))
                })?;
        }
        // Failed staging or a crash before this transaction leaves the old
        // bundle intact. Unreferenced objects are collected by maintenance.
        self.inner
            .database
            .publish_bundle(
                files.iter().map(|file| file.record.clone()).collect(),
                conflicts.clone(),
            )
            .await
            .map_err(internal)?;
        for conflict in conflicts {
            if !self.inner.serves.is_busy(&conflict) {
                let path = relative_file_path(&self.inner.storage.root, &conflict);
                if let Err(error) = remove_file_if_exists(&path).await {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "failed to retire a legacy case alias"
                    );
                }
            }
        }
        drop(lifecycle);
        drop(publication_lock);
        let protected = files
            .iter()
            .map(|file| file.relative.as_str())
            .collect::<HashSet<_>>();
        if let Err(error) = self.enforce_capacity(&protected).await {
            tracing::warn!(%error, "cache capacity enforcement did not complete");
        }
        if let Err(error) = self.collect_objects().await {
            tracing::warn!(%error, "object garbage collection did not complete");
        }
        Ok(true)
    }

    pub(crate) async fn enforce_capacity(
        &self,
        protected: &HashSet<&str>,
    ) -> Result<(), CacheFailure> {
        let Some(max_size) = self.runtime().cache.max_size else {
            return Ok(());
        };
        // Recent hits determine the eviction order, so persist them before
        // reading the least recently used records.
        self.flush_hits().await;
        let stats = self.inner.database.stats().await.map_err(internal)?;
        if stats.total_size <= max_size {
            return Ok(());
        }
        let mut remaining = stats.total_size;
        // Read candidates in bounded batches instead of materializing the
        // whole cache. A batch without a single eviction means every remaining
        // candidate is protected or in use, so another query would only repeat
        // the same head records.
        const CAPACITY_BATCH: usize = 512;
        while remaining > max_size {
            let candidates = self
                .inner
                .database
                .records_by_access_limit(CAPACITY_BATCH)
                .await
                .map_err(internal)?;
            if candidates.is_empty() {
                break;
            }
            let mut progressed = false;
            for record in candidates {
                if remaining <= max_size {
                    break;
                }
                if protected.contains(record.path.as_str()) || self.path_is_busy(&record.path) {
                    continue;
                }
                let removed = self.remove_records(vec![record]).await?;
                remaining = remaining.saturating_sub(removed.bytes);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        Ok(())
    }

    pub(crate) async fn remove_records(
        &self,
        records: Vec<ArtifactRecord>,
    ) -> Result<RemovalStats, CacheFailure> {
        let _publication_lock = lock_objects(&self.inner.storage.root).await?;
        let mut removed_paths = Vec::new();
        let mut stats = RemovalStats { files: 0, bytes: 0 };
        {
            let _lifecycle = self.inner.lifecycle.write().await;
            for record in records {
                let Some(record) = self
                    .inner
                    .database
                    .get(&record.path)
                    .await
                    .map_err(internal)?
                else {
                    continue;
                };
                if self.path_is_busy(&record.path) {
                    continue;
                }
                let file_path = recorded_file_path(&self.inner.storage.root, &record)
                    .await
                    .map_err(internal)?;
                if file_path.starts_with(self.inner.storage.root.join(".maven-haste/objects")) {
                    stats.files += 1;
                    stats.bytes = stats.bytes.saturating_add(record.file_size.max(0) as u64);
                    removed_paths.push(record.path);
                    continue;
                }
                match fs::remove_file(&file_path).await {
                    Ok(()) => {
                        stats.files += 1;
                        stats.bytes = stats.bytes.saturating_add(record.file_size.max(0) as u64);
                        removed_paths.push(record.path);
                        remove_empty_parents(file_path.parent(), &self.inner.storage.root).await;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        stats.bytes = stats.bytes.saturating_add(record.file_size.max(0) as u64);
                        removed_paths.push(record.path);
                    }
                    Err(error) => {
                        tracing::warn!(path = %file_path.display(), %error, "failed to remove cached file");
                    }
                }
            }
            self.inner
                .database
                .delete_paths(removed_paths)
                .await
                .map_err(internal)?;
        }
        self.collect_objects_locked().await?;
        Ok(stats)
    }

    pub(crate) async fn collect_objects(&self) -> Result<(), CacheFailure> {
        let _publication_lock = lock_objects(&self.inner.storage.root).await?;
        self.collect_objects_locked().await
    }

    /// Scans for removable files and then applies the removals under the
    /// lifecycle write lock. The caller must hold the publication lock so the
    /// set of referenced objects cannot change while the pass is planned.
    async fn collect_objects_locked(&self) -> Result<(), CacheFailure> {
        let plan = self.plan_object_collection().await?;
        // Nothing to remove means no write lock, so a pass that finds only
        // referenced objects never waits for or delays a cache hit.
        if plan.is_empty() {
            return Ok(());
        }
        let _lifecycle = self.inner.lifecycle.write().await;
        self.apply_object_collection(plan).await
    }

    async fn plan_object_collection(&self) -> Result<ObjectCollection, CacheFailure> {
        // Only an object that is actually on disk can replace a legacy file,
        // so start from the object directory instead of every cached record.
        let objects = self.inner.storage.root.join(".maven-haste/objects");
        let mut entries = match fs::read_dir(&objects).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(ObjectCollection {
                    legacy_files: Vec::new(),
                    orphan_objects: Vec::new(),
                });
            }
            Err(error) => return Err(internal(error)),
        };
        let mut object_entries = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(internal)? {
            let name = entry.file_name();
            let Some(hash) = name.to_str() else { continue };
            if object_path(&self.inner.storage.root, hash).is_none()
                || !entry.file_type().await.map_err(internal)?.is_file()
            {
                continue;
            }
            object_entries.push((hash.to_owned(), entry));
        }
        if object_entries.is_empty() {
            return Ok(ObjectCollection {
                legacy_files: Vec::new(),
                orphan_objects: Vec::new(),
            });
        }
        let hashes = object_entries
            .iter()
            .map(|(hash, _)| hash.clone())
            .collect();
        let records = self
            .inner
            .database
            .records_for_objects(hashes)
            .await
            .map_err(internal)?;
        let referenced: HashSet<&str> = records
            .iter()
            .map(|record| record.sha256.as_str())
            .collect();
        // A legacy Maven-layout file can remain after its record moves to an
        // object. Retire that duplicate only when the replacement is verified.
        let mut legacy_files = Vec::new();
        for record in &records {
            let legacy = relative_file_path(&self.inner.storage.root, &record.path);
            if !fs::try_exists(&legacy).await.map_err(internal)? {
                continue;
            }
            let Some(object) = object_path(&self.inner.storage.root, &record.sha256) else {
                continue;
            };
            if hash_file_with(&object, DigestAlgorithm::Sha256)
                .await
                .is_ok_and(|(size, hash)| {
                    hash == record.sha256 && size == record.file_size.max(0) as u64
                })
            {
                legacy_files.push(legacy);
            }
        }
        // A reader may still own an older record after a newer bundle was
        // published. Such readers are tracked by object hash, so collection
        // never has to skip an entire pass just because some response is
        // active. Objects younger than the grace period are also kept because
        // another process may be reading them.
        let mut orphan_objects = Vec::new();
        for (hash, entry) in object_entries {
            if referenced.contains(hash.as_str()) || self.inner.served_objects.is_busy(&hash) {
                continue;
            }
            let metadata = entry.metadata().await.map_err(internal)?;
            let old_enough = self.inner.object_grace.is_zero()
                || metadata
                    .modified()
                    .ok()
                    .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
                    .is_some_and(|age| age >= self.inner.object_grace);
            if old_enough {
                orphan_objects.push(entry.path());
            }
        }
        Ok(ObjectCollection {
            legacy_files,
            orphan_objects,
        })
    }

    async fn apply_object_collection(&self, plan: ObjectCollection) -> Result<(), CacheFailure> {
        for legacy in plan.legacy_files {
            remove_file_if_exists(&legacy).await.map_err(internal)?;
            remove_empty_parents(legacy.parent(), &self.inner.storage.root).await;
        }
        for object in plan.orphan_objects {
            remove_file_if_exists(&object).await.map_err(internal)?;
        }
        Ok(())
    }

    fn path_is_busy(&self, path: &str) -> bool {
        self.inner.flights.contains_key(path)
            || self.inner.refreshes.contains_key(path)
            || self.inner.serves.is_busy(path)
    }

    pub(crate) async fn fresh_negative_entries(
        &self,
        path: &str,
    ) -> Result<HashSet<String>, CacheFailure> {
        let entries = self
            .inner
            .database
            .negative_entries(path)
            .await
            .map_err(internal)?;
        let negative_ttl = self.runtime().cache.negative_ttl;
        let (fresh, expired): (Vec<NegativeCacheEntry>, Vec<NegativeCacheEntry>) = entries
            .into_iter()
            .partition(|entry| is_timestamp_fresh(entry.observed_at, negative_ttl));
        self.inner
            .database
            .delete_negative_entries(
                path,
                expired
                    .into_iter()
                    .map(|entry| entry.repository_id)
                    .collect(),
            )
            .await
            .map_err(internal)?;
        Ok(fresh.into_iter().map(|entry| entry.repository_id).collect())
    }
}
