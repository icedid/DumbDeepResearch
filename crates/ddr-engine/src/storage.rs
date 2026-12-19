use ddr_crawler::ScrapedDocument;
use ddr_protocol::KnowledgeNode;
use std::path::PathBuf;
use tracing::warn;

/// Disk persistence layer for raw sanitized DOM dumps (`data/raw/{node_id}.txt`)
/// and per-node structured dossiers (`data/nodes/{node_id}.json`).
#[derive(Debug, Clone)]
pub struct ArtifactStore {
    base_dir: Option<PathBuf>,
}

impl ArtifactStore {
    pub fn new(base_dir: Option<PathBuf>) -> Self {
        Self { base_dir }
    }

    pub async fn write_raw_dump(&self, node: &KnowledgeNode, docs: &[ScrapedDocument]) {
        let Some(base) = &self.base_dir else {
            return;
        };
        let raw_dir = base.join("raw");
        if let Err(err) = tokio::fs::create_dir_all(&raw_dir).await {
            warn!(%err, dir = %raw_dir.display(), "Failed to create raw dump directory");
            return;
        }

        let mut content = String::new();
        content.push_str(&format!(
            "# Node: {} ({})\n# Query: {}\n# Slot: {:?}\n# Depth: {}\n\n",
            node.topic, node.id, node.query, node.slot, node.depth
        ));

        for (idx, doc) in docs.iter().enumerate() {
            content.push_str(&format!(
                "=== SOURCE {} ===\nURL: {}\nDomain: {}\nHop: {}\nBM25: {:.3}\nDOM_SHA256: {}\n\n{}\n\n",
                idx + 1,
                doc.url,
                doc.root_domain,
                doc.hop_depth,
                doc.bm25_relevance,
                doc.dom_sha256,
                doc.clean_text
            ));
        }

        let path = raw_dir.join(format!("{}.txt", node.id));
        if let Err(err) = tokio::fs::write(&path, content).await {
            warn!(%err, path = %path.display(), "Failed to write raw dump file");
        }
    }

    pub async fn write_node_summary(&self, node: &KnowledgeNode) {
        let Some(base) = &self.base_dir else {
            return;
        };
        let nodes_dir = base.join("nodes");
        if let Err(err) = tokio::fs::create_dir_all(&nodes_dir).await {
            warn!(%err, dir = %nodes_dir.display(), "Failed to create node summary directory");
            return;
        }

        let path = nodes_dir.join(format!("{}.json", node.id));
        match serde_json::to_string_pretty(node) {
            Ok(json) => {
                if let Err(err) = tokio::fs::write(&path, json).await {
                    warn!(%err, path = %path.display(), "Failed to write node summary JSON");
                }
            }
            Err(err) => {
                warn!(%err, node_id = %node.id, "Failed to serialize node summary JSON");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddr_protocol::{FacetSlot, NodeStatus};
    use uuid::Uuid;

    fn sample_node(id: Uuid) -> KnowledgeNode {
        KnowledgeNode {
            id,
            parent_id: None,
            depth: 0,
            topic: "Solid-state batteries".into(),
            query: "solid state batteries".into(),
            slot: FacetSlot::Exploratory,
            status: NodeStatus::Complete,
            prompt_override: None,
            probe_reason: Some("CompletedQuotaMet".into()),
            asymmetry_flag: None,
            findings: Vec::new(),
            suggested_branches: Vec::new(),
            sources: Vec::new(),
        }
    }

    #[tokio::test]
    async fn noop_when_base_dir_is_none() {
        let store = ArtifactStore::new(None);
        let node = sample_node(Uuid::new_v4());
        store.write_raw_dump(&node, &[]).await;
        store.write_node_summary(&node).await;
    }

    #[tokio::test]
    async fn writes_raw_dump_and_node_summary_json() {
        let dir = std::env::temp_dir().join(format!("ddr-store-test-{}", Uuid::new_v4()));
        let store = ArtifactStore::new(Some(dir.clone()));
        let node_id = Uuid::new_v4();
        let node = sample_node(node_id);
        let doc = ScrapedDocument {
            doc_id: Uuid::new_v4(),
            node_id,
            url: "https://example.edu/battery".into(),
            root_domain: "example.edu".into(),
            branch_query: node.query.clone(),
            facet_slot: FacetSlot::Exploratory,
            hop_depth: 0,
            bm25_relevance: 0.912,
            minhash_sig: vec![1, 2, 3],
            dom_sha256: "f".repeat(64),
            clean_text: "Sulfide electrolytes achieve 450 Wh/kg energy density.".into(),
        };

        store.write_raw_dump(&node, &[doc]).await;
        store.write_node_summary(&node).await;

        let raw_path = dir.join("raw").join(format!("{node_id}.txt"));
        let raw_text = tokio::fs::read_to_string(&raw_path)
            .await
            .expect("raw dump should exist");
        assert!(raw_text.contains("# Node: Solid-state batteries"));
        assert!(raw_text.contains("https://example.edu/battery"));
        assert!(raw_text.contains("BM25: 0.912"));
        assert!(raw_text.contains("Sulfide electrolytes achieve 450 Wh/kg"));

        let json_path = dir.join("nodes").join(format!("{node_id}.json"));
        let json_text = tokio::fs::read_to_string(&json_path)
            .await
            .expect("node summary JSON should exist");
        let parsed: KnowledgeNode =
            serde_json::from_str(&json_text).expect("node summary must deserialize cleanly");
        assert_eq!(parsed.id, node_id);
        assert_eq!(parsed.topic, "Solid-state batteries");

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
