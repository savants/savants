//! Cloud event sink for K8s watcher.
//!
//! Buffers K8s state changes and posts them to the cloud API
//! in batches. Used alongside (or instead of) the FalkorDB ingestor.

use serde::Serialize;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// A K8s event to send to the cloud.
///
/// 2026-10-28: `revision` was added to make the code<->infrastructure join
/// possible at all. A census of the cloud graph found 1,257,379 events and
/// 8,443 code nodes with NO identifier in common: `source_ref` is
/// `cluster/namespace/name` and the metadata carries only Kubernetes
/// coordinates, so "which deploy changed this function" had no join key on
/// either side. A commit sha (or an image digest, which resolves to one)
/// makes `deploy_applied -> Commit -> MODIFIED -> CodeFunction` a real path
/// over edges the code indexer already writes.
///
/// `Option` and not a bare String: most resources have no revision, and an
/// empty string would be indistinguishable from "we looked and there was
/// none". `skip_serializing_if` keeps it off the wire entirely for those,
/// so the server can tell absent from unknown.
#[derive(Debug, Clone, Serialize)]
pub struct K8sEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub resource_type: String,
    pub name: String,
    pub namespace: String,
    pub action: String,
    pub severity: String,
    pub detail: String,
    pub timestamp: u64,
    /// The code revision this resource is running, when it can be
    /// determined: a git sha from a well-known annotation, else the image
    /// digest or tag. `None` when nothing identifies a revision -- never a
    /// guess, and never an empty string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Buffers events and flushes to the cloud API.
pub struct CloudEventSink {
    cloud_url: String,
    api_key: String,
    cluster: String,
    buffer: Mutex<Vec<K8sEvent>>,
    flush_threshold: usize,
}

impl CloudEventSink {
    pub fn new(cloud_url: &str, api_key: &str, cluster: &str) -> Self {
        Self {
            cloud_url: cloud_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            cluster: cluster.to_string(),
            buffer: Mutex::new(Vec::with_capacity(100)),
            flush_threshold: 5, // Flush every 5 events for near-real-time
        }
    }

    /// Record a K8s event. Flushes when buffer reaches threshold.
    ///
    /// Kept at the original arity so every existing call site stays correct;
    /// callers that know a revision use `record_with_revision`.
    pub fn record(
        &self,
        event_type: &str,
        resource_type: &str,
        name: &str,
        namespace: &str,
        action: &str,
        severity: &str,
        detail: &str,
    ) {
        self.record_with_revision(
            event_type, resource_type, name, namespace, action, severity, detail, None,
        );
    }

    /// Record a K8s event carrying the code revision it is running.
    #[allow(clippy::too_many_arguments)]
    pub fn record_with_revision(
        &self,
        event_type: &str,
        resource_type: &str,
        name: &str,
        namespace: &str,
        action: &str,
        severity: &str,
        detail: &str,
        revision: Option<&str>,
    ) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let event = K8sEvent {
            event_type: event_type.to_string(),
            resource_type: resource_type.to_string(),
            name: name.to_string(),
            namespace: namespace.to_string(),
            action: action.to_string(),
            severity: severity.to_string(),
            detail: detail.to_string(),
            timestamp: ts,
            // An empty or whitespace-only annotation value is absence, not a
            // revision. Normalising here means no call site can push "" and
            // have the server store it as if it meant something.
            revision: revision
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string),
        };

        let should_flush = {
            let mut buf = self.buffer.lock().unwrap();
            buf.push(event);
            buf.len() >= self.flush_threshold
        };

        if should_flush {
            self.flush();
        }
    }

    /// Flush all buffered events to the cloud API.
    pub fn flush(&self) {
        let events: Vec<K8sEvent> = {
            let mut buf = self.buffer.lock().unwrap();
            if buf.is_empty() {
                return;
            }
            std::mem::take(&mut *buf)
        };

        let count = events.len();
        let body = serde_json::json!({
            "cluster": self.cluster,
            "events": events,
        });

        let body_str = serde_json::to_string(&body).unwrap();
        let url = format!("{}/api/v1/events/k8s", self.cloud_url);

        // Fire and forget - use curl subprocess (will be replaced with reqwest later)
        match std::process::Command::new("curl")
            .args([
                "-s", "--max-time", "10",
                "-X", "POST",
                "-H", &format!("Authorization: Bearer {}", self.api_key),
                "-H", "Content-Type: application/json",
                "-d", &body_str,
                &url,
            ])
            .output()
        {
            Ok(output) => {
                if output.status.success() {
                    eprintln!("[k8s-cloud] Flushed {} events to cloud", count);
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    eprintln!("[k8s-cloud] Flush failed: {}", stderr.chars().take(100).collect::<String>());
                }
            }
            Err(e) => {
                eprintln!("[k8s-cloud] Flush error: {}", e);
            }
        }
    }
}

impl Drop for CloudEventSink {
    fn drop(&mut self) {
        // Flush remaining events on shutdown
        self.flush();
    }
}

/// Annotations that conventionally carry the git revision of a deployed
/// resource, in order of preference. The first two are set by Argo CD and
/// Flux; `app.kubernetes.io/version` is the standard recommended label/
/// annotation key, which may hold a sha or a semver -- either is a usable
/// join key as long as we do not claim it is a sha.
const REVISION_ANNOTATIONS: &[&str] = &[
    "argocd.argoproj.io/revision",
    "fluxcd.io/sync-revision",
    "savants.dev/revision",
    "app.kubernetes.io/version",
];

/// Extract a code revision from a resource's annotations and container
/// images, preferring an explicit revision annotation over an image
/// reference.
///
/// Returns `None` rather than a guess. A caller must be able to distinguish
/// "this deploy runs sha abc123" from "we could not tell", because the whole
/// point of the field is to be a join key: a wrong value silently attributes
/// an incident to the wrong commit, which is worse than no attribution.
///
/// Image handling: a digest (`@sha256:...`) is preferred over a tag, since a
/// tag is mutable and two deploys of `:latest` are not the same code. A bare
/// `:latest` is rejected outright -- it identifies nothing.
pub fn extract_revision(
    annotations: Option<&std::collections::BTreeMap<String, String>>,
    images: &[String],
) -> Option<String> {
    if let Some(ann) = annotations {
        for key in REVISION_ANNOTATIONS {
            if let Some(v) = ann.get(*key) {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }

    // Prefer a digest from any image, then a usable tag.
    for img in images {
        if let Some(idx) = img.find("@sha256:") {
            let digest = &img[idx + 1..];
            if digest.len() > "sha256:".len() {
                return Some(digest.to_string());
            }
        }
    }
    for img in images {
        // Split off the tag, but not a registry port: `reg:5000/app` has a
        // colon that is not a tag separator, so only look after the last '/'.
        let last_segment_start = img.rfind('/').map(|i| i + 1).unwrap_or(0);
        if let Some(colon) = img[last_segment_start..].rfind(':') {
            let tag = img[last_segment_start + colon + 1..].trim();
            if !tag.is_empty() && tag != "latest" {
                return Some(tag.to_string());
            }
        }
    }

    None
}

#[cfg(test)]
mod revision_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn ann(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn no_annotations_and_no_images_is_none_not_empty_string() {
        assert_eq!(extract_revision(None, &[]), None);
    }

    #[test]
    fn an_explicit_revision_annotation_wins_over_an_image() {
        let a = ann(&[("argocd.argoproj.io/revision", "abc123def")]);
        let imgs = vec!["reg/app@sha256:deadbeefcafe".to_string()];
        assert_eq!(extract_revision(Some(&a), &imgs), Some("abc123def".into()));
    }

    #[test]
    fn annotation_preference_order_is_honoured() {
        // Both present: argo is preferred over the generic version key.
        let a = ann(&[
            ("app.kubernetes.io/version", "1.2.3"),
            ("argocd.argoproj.io/revision", "abc123"),
        ]);
        assert_eq!(extract_revision(Some(&a), &[]), Some("abc123".into()));
    }

    #[test]
    fn a_whitespace_only_annotation_is_absence_not_a_revision() {
        let a = ann(&[("argocd.argoproj.io/revision", "   ")]);
        assert_eq!(extract_revision(Some(&a), &[]), None);
    }

    #[test]
    fn a_digest_is_preferred_over_a_tag_even_on_a_later_image() {
        let imgs = vec![
            "reg/sidecar:v1".to_string(),
            "reg/app@sha256:deadbeefcafe".to_string(),
        ];
        assert_eq!(
            extract_revision(None, &imgs),
            Some("sha256:deadbeefcafe".into()),
        );
    }

    #[test]
    fn latest_is_rejected_because_it_identifies_nothing() {
        let imgs = vec!["reg/app:latest".to_string()];
        assert_eq!(extract_revision(None, &imgs), None);
    }

    #[test]
    fn a_registry_port_is_not_mistaken_for_a_tag() {
        // `reg:5000/app` has a colon before the last '/', which a naive
        // rfind(':') over the whole string would read as the tag "5000/app".
        let imgs = vec!["reg:5000/app".to_string()];
        assert_eq!(extract_revision(None, &imgs), None);
        let tagged = vec!["reg:5000/app:v2".to_string()];
        assert_eq!(extract_revision(None, &tagged), Some("v2".into()));
    }

    #[test]
    fn an_untagged_image_yields_none_rather_than_the_image_name() {
        let imgs = vec!["reg/app".to_string()];
        assert_eq!(extract_revision(None, &imgs), None);
    }

    #[test]
    fn record_normalises_an_empty_revision_to_none() {
        let sink = CloudEventSink::new("http://localhost", "k", "c");
        sink.record_with_revision("t", "Deployment", "n", "ns", "applied", "info", "", Some("  "));
        let buf = sink.buffer.lock().unwrap();
        assert_eq!(buf[0].revision, None, "an empty revision must not reach the wire");
    }

    #[test]
    fn plain_record_still_sends_no_revision() {
        let sink = CloudEventSink::new("http://localhost", "k", "c");
        sink.record("t", "Pod", "n", "ns", "applied", "info", "");
        let buf = sink.buffer.lock().unwrap();
        assert_eq!(buf[0].revision, None);
    }
}
