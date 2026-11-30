
use crate::config::{HashListSource, Moderation};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use sha1::Digest;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    Blake3,
    Sha256,
    Sha1,
}

impl Algorithm {
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "blake3" => Some(Self::Blake3),
            "sha256" => Some(Self::Sha256),
            "sha1" => Some(Self::Sha1),
            _ => None,
        }
    }

    fn digest(self, bytes: &[u8]) -> String {
        match self {
            Self::Blake3 => blake3::hash(bytes).to_hex().to_string(),
            Self::Sha256 => hex::encode(sha2::Sha256::digest(bytes)),
            Self::Sha1 => hex::encode(sha1::Sha1::digest(bytes)),
        }
    }
}

struct HashList {
    name: String,
    algorithm: Algorithm,
    digests: HashSet<String>,
}

pub struct HashLists {
    lists: Vec<HashList>,
}

impl HashLists {
    pub fn load(moderation: &Moderation) -> anyhow::Result<Self> {
        let mut lists = Vec::new();

        if !moderation.upload_hash_blocklist.is_empty() {
            lists.push(HashList {
                name: "config".into(),
                algorithm: Algorithm::Blake3,
                digests: moderation
                    .upload_hash_blocklist
                    .iter()
                    .map(|h| h.trim().to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect(),
            });
        }

        for source in &moderation.upload_hash_lists {
            lists.push(load_file(source)?);
        }

        for list in &lists {
            tracing::info!(
                target: crate::logcat::SCAN,
                list = %list.name,
                algorithm = ?list.algorithm,
                entries = list.digests.len(),
                "upload hash list loaded"
            );
        }
        Ok(Self { lists })
    }

    /// Whether any configured list needs a SHA-256 digest. Lets the streaming
    /// upload path skip an expensive hash nobody will compare against.
    pub fn needs_sha256(&self) -> bool {
        self.lists.iter().any(|l| l.algorithm == Algorithm::Sha256)
    }

    /// Whether any configured list needs a SHA-1 digest.
    pub fn needs_sha1(&self) -> bool {
        self.lists.iter().any(|l| l.algorithm == Algorithm::Sha1)
    }

    pub fn matches(&self, bytes: &[u8]) -> Option<&str> {
        let digests = UploadDigests::of(bytes);
        self.matches_digests(&digests)
    }

    pub fn matches_digests(&self, digests: &UploadDigests) -> Option<&str> {
        for algorithm in [Algorithm::Blake3, Algorithm::Sha256, Algorithm::Sha1] {
            let digest = match algorithm {
                Algorithm::Blake3 => Some(&digests.blake3),
                Algorithm::Sha256 => digests.sha256.as_ref(),
                Algorithm::Sha1 => digests.sha1.as_ref(),
            };
            // A digest that was not computed (no list asked for it) cannot
            // produce a hit, but must not stop the other algorithms either.
            let Some(digest) = digest else { continue; };
            let mut of_this_algorithm =
                self.lists.iter().filter(|l| l.algorithm == algorithm).peekable();
            if of_this_algorithm.peek().is_none() {
                continue;
            }
            if let Some(hit) = of_this_algorithm.find(|l| l.digests.contains(digest)) {
                return Some(&hit.name);
            }
        }
        None
    }

    pub fn entries(&self) -> usize {
        self.lists.iter().map(|l| l.digests.len()).sum()
    }
}

fn load_file(source: &HashListSource) -> anyhow::Result<HashList> {
    let algorithm = Algorithm::parse(&source.algorithm).ok_or_else(|| {
        anyhow::anyhow!(
            "hash list {}: unknown algorithm {:?} (blake3, sha256 or sha1)",
            source.name,
            source.algorithm
        )
    })?;
    let text = std::fs::read_to_string(&source.path).map_err(|e| {
        anyhow::anyhow!("hash list {}: reading {}: {e}", source.name, source.path.display())
    })?;
    let digests = text
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter_map(|line| line.split_whitespace().next())
        .map(|d| d.to_ascii_lowercase())
        .filter(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_hexdigit()))
        .collect();
    Ok(HashList { name: source.name.clone(), algorithm, digests })
}

/// The digests an upload is screened against, computed once over the bytes.
/// BLAKE3 is always present — it is also the object's storage key. SHA-256 and
/// SHA-1 are optional because a streamed upload computes them while the body
/// arrives, and only when a configured list will actually compare against them.
pub struct UploadDigests {
    pub blake3: String,
    pub sha256: Option<String>,
    pub sha1: Option<String>,
}

impl UploadDigests {
    /// Computes every digest. Kept for callers that hold the whole object and
    /// do not know which lists are configured.
    pub fn of(bytes: &[u8]) -> Self {
        Self {
            blake3: Algorithm::Blake3.digest(bytes),
            sha256: Some(Algorithm::Sha256.digest(bytes)),
            sha1: Some(Algorithm::Sha1.digest(bytes)),
        }
    }

    /// Computes only the digests the configured lists can use.
    pub fn of_for(bytes: &[u8], lists: &HashLists) -> Self {
        Self {
            blake3: Algorithm::Blake3.digest(bytes),
            sha256: lists.needs_sha256().then(|| Algorithm::Sha256.digest(bytes)),
            sha1: lists.needs_sha1().then(|| Algorithm::Sha1.digest(bytes)),
        }
    }
}

pub async fn screen_upload(
    state: &AppState,
    uploader: &str,
    hash: &str,
    bytes: &[u8],
) -> ApiResult<()> {
    let digests = UploadDigests::of_for(bytes, &state.hash_lists);
    screen_upload_digests(state, uploader, &digests, hash, bytes.len()).await
}

pub async fn screen_upload_digests(
    state: &AppState,
    uploader: &str,
    digests: &UploadDigests,
    hash: &str,
    size: usize,
) -> ApiResult<()> {
    crate::metrics::Metrics::bump(&state.metrics.media_scans, 1);
    let Some(list) = state.hash_lists.matches_digests(digests) else {
        return Ok(());
    };
    crate::metrics::Metrics::bump(&state.metrics.media_scan_matches, 1);

    tracing::warn!(
        target: crate::logcat::SCAN,
        list = %list,
        uploader = %uploader,
        hash = %hash,
        size = size,
        "upload refused: content matches a hash list"
    );
    if let Err(err) = crate::federation::routes::record_scan_hit(state, uploader, hash, list).await
    {
        crate::metrics::Metrics::bump(&state.metrics.media_scan_failures, 1);
        tracing::error!(
            target: crate::logcat::SCAN,
            list = %list,
            hash = %hash,
            error = %err,
            "upload was refused but the hash-list finding could not be filed; it will not \
             appear in the takedown queue"
        );
    }

    // Uploader must not be able to probe list contents via rejections.
    Err(ApiError::Forbidden(
        "this file matches a hash list this origin screens uploads against, so it was not \
         stored. If you believe that is wrong, contact this server's operator."
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists_for(algorithm: Algorithm, digest: String) -> HashLists {
        HashLists {
            lists: vec![HashList {
                name: format!("list-{algorithm:?}"),
                algorithm,
                digests: std::iter::once(digest).collect(),
            }],
        }
    }

    #[test]
    fn every_algorithm_matches_and_rejects_the_same_upload() {
        let bytes = b"the quick brown fox jumps over the lazy dog";
        for algorithm in [Algorithm::Blake3, Algorithm::Sha256, Algorithm::Sha1] {
            let expected = format!("list-{algorithm:?}");

            let matching = lists_for(algorithm, algorithm.digest(bytes));
            let digests = UploadDigests::of_for(bytes, &matching);
            assert_eq!(
                matching.matches_digests(&digests),
                Some(expected.as_str()),
                "{algorithm:?} list did not refuse an upload of its own hash"
            );

            let clean = lists_for(algorithm, algorithm.digest(b"an unrelated payload"));
            let digests = UploadDigests::of_for(bytes, &clean);
            assert_eq!(
                clean.matches_digests(&digests),
                None,
                "{algorithm:?} list refused an upload it has no hash for"
            );
        }
    }

    #[test]
    fn sha_digests_are_skipped_when_no_list_needs_them() {
        let bytes = b"only a blake3 list is configured";
        let lists = lists_for(Algorithm::Blake3, Algorithm::Blake3.digest(bytes));
        assert!(!lists.needs_sha256());
        assert!(!lists.needs_sha1());

        let digests = UploadDigests::of_for(bytes, &lists);
        assert!(digests.sha256.is_none());
        assert!(digests.sha1.is_none());
        assert_eq!(lists.matches_digests(&digests), Some("list-Blake3"));
    }

    #[test]
    fn sha_digests_are_computed_when_a_list_needs_them() {
        let bytes = b"sha lists are configured";
        for (algorithm, needs) in [
            (Algorithm::Sha256, 0),
            (Algorithm::Sha1, 1),
        ] {
            let lists = lists_for(algorithm, "00".repeat(if needs == 0 { 32 } else { 20 }));
            assert_eq!(lists.needs_sha256(), needs == 0);
            assert_eq!(lists.needs_sha1(), needs == 1);

            let digests = UploadDigests::of_for(bytes, &lists);
            assert_eq!(digests.sha256.is_some(), needs == 0);
            assert_eq!(digests.sha1.is_some(), needs == 1);
        }
    }
}
