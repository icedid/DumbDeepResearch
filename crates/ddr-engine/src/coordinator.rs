use crate::steering::SteeringPolicy;
use crate::storage::ArtifactStore;
use ddr_crawler::{
    cleaner::DomCleaner,
    frontier::FrontierGuard,
    metrics::{compute_bm25_relevance, compute_minhash, tokenize_content, word_count},
    search_client::MetaSearchClient,
    HttpFetcher, PageNode, ProbeStatus, ScrapedDocument, SearchProbe,
};
use ddr_knowledge::{
    discovery::{classify_facet_slot, CascadedDiscovery},
    equalizer::PerspectiveEqualizer,
    extractor::ClaimExtractor,
    ollama::{json_f32, json_str, OllamaClient},
    orthogonality::OrthogonalityGate,
    KnowledgeGraph,
};
use ddr_protocol::{
    AtomicClaim, ClientAction, EngineBroadcast, ExecutionMode, FacetSlot, KnowledgeNode,
    NodeStatus, SourceMetadata, SuggestedBranch,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

const DEFAULT_MAX_DEPTH: u8 = 2;
const DEFAULT_MAX_SOURCES: usize = 5;
const DEFAULT_DOMAIN_CEILING: usize = 2;
const DEFAULT_NOVELTY_THRESHOLD: f32 = 0.6;
const DEFAULT_BRANCH_COUNT: usize = 3;
const MAX_CRAWL_HOPS: u8 = 2;
const MAX_CITATIONS_PER_PAGE: usize = 2;
const MIN_FALLBACK_WORDS: usize = 30;

/// Runtime configuration for `ResearchCoordinator`.
#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    pub search_endpoint: String,
    pub data_dir: Option<PathBuf>,
    pub use_ollama: bool,
    pub ollama_url: String,
    pub ollama_model: Option<String>,
    pub max_concurrent_fetches: usize,
    pub min_quality_words: usize,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        let search_endpoint = std::env::var("DDR_SEARCH_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());
        let data_dir = match std::env::var("DDR_DATA_DIR") {
            Ok(v) if v.trim().is_empty() || v == "none" => None,
            Ok(v) => Some(PathBuf::from(v)),
            Err(_) => Some(PathBuf::from("data")),
        };
        let use_ollama = match std::env::var("DDR_USE_OLLAMA") {
            Ok(v) => !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            ),
            Err(_) => true,
        };
        let ollama_url = std::env::var("DDR_OLLAMA_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:11434".to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();
        let ollama_model = std::env::var("DDR_OLLAMA_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let min_quality_words = std::env::var("DDR_MIN_QUALITY_WORDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(250);

        Self {
            search_endpoint,
            data_dir,
            use_ollama,
            ollama_url,
            ollama_model,
            max_concurrent_fetches: 6,
            min_quality_words,
        }
    }
}

/// Session-level execution parameters controlled by `ClientAction::Start`.
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    pub max_depth: u8,
    pub max_sources: usize,
    pub mode: ExecutionMode,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            max_sources: DEFAULT_MAX_SOURCES,
            mode: ExecutionMode::InteractiveSteered,
        }
    }
}

/// Grounding evidence handed to `BranchPlanner` when proposing follow-up branches.
pub struct BranchContext<'a> {
    pub node: &'a KnowledgeNode,
    pub ancestry: &'a [KnowledgeNode],
    pub existing_topics: &'a [String],
    pub docs: &'a [ScrapedDocument],
    pub claims: &'a [AtomicClaim],
    pub headings: &'a [String],
    pub source_titles: &'a [String],
    pub macro_facets: &'a [String],
    pub target_count: usize,
}

fn default_branch_score() -> f32 {
    0.78
}

/// Sub-component of `ResearchCoordinator` responsible for synthesizing orthogonal
/// child branches via an explicit Ollama call, backed by `CascadedDiscovery` + `OrthogonalityGate`.
#[derive(Clone)]
pub struct BranchPlanner {
    use_ollama: bool,
    ollama: OllamaClient,
}

impl BranchPlanner {
    pub fn new(use_ollama: bool, ollama_url: String, ollama_model: Option<String>) -> Self {
        Self::with_client(use_ollama, OllamaClient::new(ollama_url, ollama_model))
    }

    pub fn with_client(use_ollama: bool, ollama: OllamaClient) -> Self {
        Self { use_ollama, ollama }
    }

    /// Generates `ctx.target_count` follow-up research branches using Ollama when enabled
    /// and reachable, falling back seamlessly to `CascadedDiscovery` + `OrthogonalityGate`.
    pub async fn propose_branches(&self, ctx: &BranchContext<'_>) -> Vec<SuggestedBranch> {
        if ctx.target_count == 0 {
            return Vec::new();
        }

        let fallback_pool = CascadedDiscovery::synthesize_candidate_branches(
            &ctx.node.query,
            ctx.docs,
            ctx.macro_facets,
            8,
        );
        let fallback_branches = OrthogonalityGate::filter_orthogonal_branches(
            &ctx.node.query,
            fallback_pool,
            ctx.target_count,
        );

        if !self.use_ollama || !self.ollama.is_configured() {
            return fallback_branches;
        }

        let llm_candidates = self.propose_via_ollama(ctx, ctx.target_count + 2).await;
        if llm_candidates.is_empty() {
            return fallback_branches;
        }

        let mut selected = OrthogonalityGate::filter_orthogonal_branches(
            &ctx.node.query,
            llm_candidates.clone(),
            ctx.target_count,
        );

        // If strict zero-token overlap dropped valid LLM branches that share a domain noun
        // (e.g. "electrolyte" across two distinct mechanisms), top up with remaining LLM
        // branches sorted by lowest overlap before falling back to PRF keywords.
        if selected.len() < ctx.target_count {
            let root_tokens: HashSet<String> =
                tokenize_content(&ctx.node.query).into_iter().collect();
            for max_overlap in [0.55_f32, 0.85_f32] {
                let mut scored: Vec<(f32, &SuggestedBranch)> = llm_candidates
                    .iter()
                    .filter(|cand| !selected.iter().any(|s| s.topic.eq_ignore_ascii_case(&cand.topic)))
                    .map(|cand| (token_overlap_ratio(cand, &selected, &root_tokens), cand))
                    .filter(|(ov, _)| *ov < max_overlap)
                    .collect();
                scored.sort_by(|a, b| a.0.total_cmp(&b.0));

                for (_, cand) in scored {
                    if selected.len() >= ctx.target_count {
                        break;
                    }
                    selected.push(cand.clone());
                }
                if selected.len() >= ctx.target_count {
                    break;
                }
            }
        }

        for fb in fallback_branches {
            if selected.len() >= ctx.target_count {
                break;
            }
            if !selected
                .iter()
                .any(|s| s.topic.eq_ignore_ascii_case(&fb.topic))
            {
                selected.push(fb);
            }
        }

        selected
    }

    async fn propose_via_ollama(
        &self,
        ctx: &BranchContext<'_>,
        request_count: usize,
    ) -> Vec<SuggestedBranch> {
        let prompt = build_branch_prompt(ctx, request_count);
        let output = match self
            .ollama
            .generate_json(&prompt, 0.2, 1024, "BranchPlanner")
            .await
        {
            Ok(out) => out,
            Err(reason) => {
                warn!(
                    node_id = %ctx.node.id,
                    %reason,
                    "Ollama branch generation failed; falling back to algorithmic branch discovery"
                );
                return Vec::new();
            }
        };

        let Some(raw_branches) = output.value.get("branches").and_then(|v| v.as_array()) else {
            warn!(
                node_id = %ctx.node.id,
                model = %output.model,
                "Ollama branch response missing `branches` array; falling back"
            );
            return Vec::new();
        };

        let blocked_topics: HashSet<String> = ctx
            .existing_topics
            .iter()
            .chain(ctx.ancestry.iter().map(|n| &n.topic))
            .chain(std::iter::once(&ctx.node.topic))
            .map(|t| t.trim().to_ascii_lowercase())
            .collect();
        let current_query_lower = ctx.node.query.trim().to_ascii_lowercase();

        let mut candidates = Vec::new();
        let mut seen_topics = HashSet::new();

        for item in raw_branches {
            let topic = clean_phrase(&json_str(item, "topic"), 60);
            let query = clean_phrase(&json_str(item, "query"), 90);
            if topic.is_empty() || query.is_empty() {
                continue;
            }
            let topic_lower = topic.to_ascii_lowercase();
            let query_lower = query.to_ascii_lowercase();
            if blocked_topics.contains(&topic_lower) || query_lower == current_query_lower {
                continue;
            }
            if !seen_topics.insert(topic_lower) {
                continue;
            }

            let raw_slot = json_str(item, "slot");
            let rationale = json_str(item, "rationale");
            let raw_score = json_f32(item, "significance_score", default_branch_score());
            let slot = parse_facet_slot(&raw_slot, &topic, &rationale);
            let significance_score = if raw_score.is_finite() {
                raw_score.clamp(0.45, 0.98)
            } else {
                default_branch_score()
            };

            candidates.push(SuggestedBranch {
                topic,
                query,
                slot,
                significance_score,
            });
        }

        if candidates.is_empty() {
            warn!(
                node_id = %ctx.node.id,
                model = %output.model,
                "Ollama BranchPlanner yielded 0 usable branches after filtering; falling back"
            );
        } else {
            let labels: Vec<&str> = candidates.iter().map(|b| b.topic.as_str()).collect();
            info!(
                node_id = %ctx.node.id,
                model = %output.model,
                elapsed_ms = output.elapsed_ms,
                branches = ?labels,
                "Ollama BranchPlanner synthesized follow-up branches"
            );
        }

        candidates
    }
}

fn parse_facet_slot(raw_slot: &str, topic: &str, rationale: &str) -> FacetSlot {
    match raw_slot.trim().to_ascii_lowercase().as_str() {
        "mechanistic" => FacetSlot::Mechanistic,
        "quantitative" => FacetSlot::Quantitative,
        "economic" => FacetSlot::Economic,
        "comparative" => FacetSlot::Comparative,
        "exploratory" => FacetSlot::Exploratory,
        _ => classify_facet_slot(topic, rationale),
    }
}

fn clean_phrase(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c: char| matches!(c, '"' | '\'' | '-' | '*'));
    trimmed.chars().take(max_chars).collect::<String>().trim().to_string()
}

fn token_overlap_ratio(
    candidate: &SuggestedBranch,
    selected: &[SuggestedBranch],
    root_tokens: &HashSet<String>,
) -> f32 {
    let cand_tokens: HashSet<String> = tokenize_content(&format!("{} {}", candidate.topic, candidate.query))
        .into_iter()
        .filter(|t| !root_tokens.contains(t))
        .collect();
    if cand_tokens.is_empty() {
        return 1.0;
    }
    selected
        .iter()
        .map(|prev| {
            let prev_tokens: HashSet<String> =
                tokenize_content(&format!("{} {}", prev.topic, prev.query))
                    .into_iter()
                    .filter(|t| !root_tokens.contains(t))
                    .collect();
            let inter = cand_tokens.intersection(&prev_tokens).count() as f32;
            let union = cand_tokens.union(&prev_tokens).count() as f32;
            if union == 0.0 {
                0.0
            } else {
                inter / union
            }
        })
        .fold(0.0_f32, f32::max)
}

fn build_branch_prompt(ctx: &BranchContext<'_>, request_count: usize) -> String {
    let mut sections = Vec::new();

    sections.push(format!(
        "Current Node Topic: {}\nSearch Query Used: {}\nDepth: {}",
        ctx.node.topic, ctx.node.query, ctx.node.depth
    ));

    if let Some(ov) = ctx
        .node
        .prompt_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(format!("User Probe Focus Override: {ov}"));
    }

    if ctx.ancestry.len() > 1 {
        let trail: Vec<&str> = ctx.ancestry.iter().map(|n| n.topic.as_str()).collect();
        sections.push(format!("Research Trail: {}", trail.join(" -> ")));
    }

    if !ctx.existing_topics.is_empty() {
        let existing: Vec<&str> = ctx.existing_topics.iter().take(12).map(String::as_str).collect();
        sections.push(format!(
            "Already Explored / Existing Nodes (DO NOT repeat these): {}",
            existing.join(", ")
        ));
    }

    if !ctx.claims.is_empty() {
        let claim_lines: Vec<String> = ctx
            .claims
            .iter()
            .take(6)
            .map(|c| format!("- [{:?}] {}", c.polarity, c.statement))
            .collect();
        sections.push(format!("Key Findings Extracted:\n{}", claim_lines.join("\n")));
    }

    if !ctx.headings.is_empty() {
        let heading_lines: Vec<String> = ctx
            .headings
            .iter()
            .take(15)
            .map(|h| format!("- {h}"))
            .collect();
        sections.push(format!(
            "Article Section Headings Discovered:\n{}",
            heading_lines.join("\n")
        ));
    } else if !ctx.source_titles.is_empty() {
        let title_lines: Vec<String> = ctx
            .source_titles
            .iter()
            .take(6)
            .map(|t| format!("- {t}"))
            .collect();
        sections.push(format!("Source Titles:\n{}", title_lines.join("\n")));
    }

    if !ctx.macro_facets.is_empty() {
        let facets: Vec<&str> = ctx.macro_facets.iter().take(6).map(String::as_str).collect();
        sections.push(format!("Search Autocomplete Facets: {}", facets.join(" | ")));
    }

    if ctx.claims.is_empty() && !ctx.docs.is_empty() {
        let excerpts: Vec<String> = ctx
            .docs
            .iter()
            .take(2)
            .enumerate()
            .map(|(i, d)| {
                let snippet: String = d.clean_text.chars().take(350).collect();
                format!("[Doc {}] {}", i + 1, snippet)
            })
            .collect();
        sections.push(format!("Source Excerpts:\n{}", excerpts.join("\n")));
    }

    format!(
        "You are the Branch Planner for DumbDeepResearch, a visual research tree.\n\
         Your job is to propose {request_count} distinct, high-signal follow-up research branches expanding on the current node.\n\n\
         Rules:\n\
         1. Each `topic` must be a crisp, specific 2-5 word subtopic title (e.g. \"Sulfide Electrolyte Stability\", \"Grid-Scale Unit Economics\"). NEVER output single generic words like \"However\", \"Cost\", \"Performance\", or full questions.\n\
         2. Each `query` must be a focused 3-7 word web search query combining the core subject with that specific angle so search engines return deep technical/analytical sources.\n\
         3. Spread branches across distinct analytical angles (`slot`): \"Mechanistic\", \"Quantitative\", \"Economic\", \"Comparative\", \"Exploratory\".\n\
         4. Every branch must cover a genuinely different tension, sub-mechanism, tradeoff, or gap.\n\
         5. Set `significance_score` between 0.60 and 0.96.\n\
         6. Return ONLY valid JSON matching:\n\
         {{\"branches\": [{{\"topic\": string, \"query\": string, \"slot\": \"Mechanistic\"|\"Quantitative\"|\"Economic\"|\"Comparative\"|\"Exploratory\", \"significance_score\": number}}]}}\n\n\
         {}",
        sections.join("\n\n")
    )
}

/// Orchestrates the lifecycle between the Knowledge Graph (`ddr-knowledge`)
/// and the bounded Node Explore Algorithm (`ddr-crawler`), supporting both
/// Human-Steered and Autonomous Free Exploration modes.
#[derive(Clone)]
pub struct ResearchCoordinator {
    pub graph: Arc<RwLock<KnowledgeGraph>>,
    pub active_tokens: Arc<Mutex<HashMap<Uuid, CancellationToken>>>,
    pub broadcast_tx: broadcast::Sender<EngineBroadcast>,
    pub session_config: Arc<RwLock<SessionConfig>>,
    pub config: Arc<CoordinatorConfig>,
    fetch_semaphore: Arc<Semaphore>,
    fetcher: HttpFetcher,
    storage: ArtifactStore,
    ollama: OllamaClient,
    branch_planner: BranchPlanner,
}

impl ResearchCoordinator {
    pub fn new(broadcast_tx: broadcast::Sender<EngineBroadcast>) -> Self {
        Self::with_config(broadcast_tx, CoordinatorConfig::default())
    }

    pub fn with_config(
        broadcast_tx: broadcast::Sender<EngineBroadcast>,
        config: CoordinatorConfig,
    ) -> Self {
        let storage = ArtifactStore::new(config.data_dir.clone());
        let fetch_semaphore = Arc::new(Semaphore::new(config.max_concurrent_fetches.max(1)));
        let ollama = OllamaClient::new(config.ollama_url.clone(), config.ollama_model.clone());
        let branch_planner = BranchPlanner::with_client(config.use_ollama, ollama.clone());
        Self {
            graph: Arc::new(RwLock::new(KnowledgeGraph::new())),
            active_tokens: Arc::new(Mutex::new(HashMap::new())),
            broadcast_tx,
            session_config: Arc::new(RwLock::new(SessionConfig::default())),
            config: Arc::new(config),
            fetch_semaphore,
            fetcher: HttpFetcher::new(),
            storage,
            ollama,
            branch_planner,
        }
    }

    /// Handles incoming actions from the UI or Autonomous Policy (`START`, `EXPLORE`, `PROBE`, `PRUNE`, `RESET`).
    pub async fn handle_action(&self, action: ClientAction) {
        match action {
            ClientAction::Start {
                topic,
                max_depth,
                max_sources,
                mode,
            } => {
                self.start_session(topic, max_depth, max_sources, mode)
                    .await;
            }
            ClientAction::Explore { node_id } => {
                self.explore_node(node_id).await;
            }
            ClientAction::Probe {
                node_id,
                custom_query,
                prompt_override,
            } => {
                self.probe_node(node_id, custom_query, prompt_override)
                    .await;
            }
            ClientAction::Prune { node_id } => {
                self.prune_node(node_id).await;
            }
            ClientAction::Reset => {
                self.reset_session().await;
            }
        }
    }

    async fn reset_session(&self) {
        self.cancel_all_tokens().await;
        {
            let mut graph = self.graph.write().await;
            graph.clear();
        }
        let cfg = *self.session_config.read().await;
        self.emit(EngineBroadcast::GraphSnapshot {
            nodes: Vec::new(),
            max_depth: cfg.max_depth,
            max_sources: cfg.max_sources,
            mode: cfg.mode,
        });
    }

    async fn start_session(
        &self,
        topic: String,
        max_depth: u8,
        max_sources: usize,
        mode: ExecutionMode,
    ) {
        let trimmed_topic = topic.trim().to_string();
        if trimmed_topic.is_empty() {
            warn!("Ignoring Start action with empty topic");
            return;
        }

        info!(topic = %trimmed_topic, max_depth, max_sources, ?mode, "Starting research session");

        // Cancel any previous session tasks and reset graph if non-empty.
        self.cancel_all_tokens().await;
        let had_existing_nodes = {
            let mut graph = self.graph.write().await;
            let non_empty = !graph.index_map.is_empty();
            if non_empty {
                graph.clear();
            }
            non_empty
        };

        {
            let mut cfg = self.session_config.write().await;
            cfg.max_depth = max_depth.clamp(1, 5);
            cfg.max_sources = max_sources.clamp(1, 15);
            cfg.mode = mode;
        }

        if had_existing_nodes {
            let cfg = *self.session_config.read().await;
            self.emit(EngineBroadcast::GraphSnapshot {
                nodes: Vec::new(),
                max_depth: cfg.max_depth,
                max_sources: cfg.max_sources,
                mode: cfg.mode,
            });
        }

        let root_node = KnowledgeNode {
            id: Uuid::new_v4(),
            parent_id: None,
            depth: 0,
            topic: trimmed_topic.clone(),
            query: trimmed_topic,
            slot: FacetSlot::Exploratory,
            status: NodeStatus::Queued,
            prompt_override: None,
            probe_reason: None,
            asymmetry_flag: None,
            findings: Vec::new(),
            suggested_branches: Vec::new(),
            sources: Vec::new(),
        };

        {
            let mut graph = self.graph.write().await;
            graph.insert_node(root_node.clone());
        }

        self.emit(EngineBroadcast::NodeAdded {
            node: root_node.clone(),
        });
        self.spawn_node_explore(root_node);
    }

    async fn explore_node(&self, node_id: Uuid) {
        let maybe_node = {
            let mut graph = self.graph.write().await;
            let Some(node) = graph.get_node_mut(&node_id) else {
                warn!(%node_id, "Explore requested for unknown node");
                return;
            };

            if matches!(
                node.status,
                NodeStatus::Queued | NodeStatus::Searching | NodeStatus::Scraping | NodeStatus::Pruned
            ) {
                debug!(%node_id, status = ?node.status, "Ignoring Explore for node in current state");
                return;
            }

            node.status = NodeStatus::Queued;
            node.probe_reason = None;
            node.clone()
        };

        self.emit(EngineBroadcast::NodeUpdated {
            node_id,
            status: NodeStatus::Queued,
            node: maybe_node.clone(),
        });
        self.spawn_node_explore(maybe_node);
    }

    async fn probe_node(
        &self,
        node_id: Uuid,
        custom_query: String,
        prompt_override: Option<String>,
    ) {
        let trimmed_query = custom_query.trim().to_string();
        if trimmed_query.is_empty() {
            warn!(%node_id, "Ignoring Probe with empty custom_query");
            return;
        }

        // Cancel any in-flight exploration for this node before re-probing.
        self.cancel_token(&node_id).await;

        let (maybe_node, pruned_children) = {
            let mut graph = self.graph.write().await;
            let descendants = graph.descendants(&node_id);
            let mut pruned_ids = Vec::new();
            for desc_id in descendants {
                if let Some(child) = graph.get_node_mut(&desc_id) {
                    if child.status == NodeStatus::Proposed {
                        child.status = NodeStatus::Pruned;
                        pruned_ids.push(desc_id);
                    }
                }
            }

            let Some(node) = graph.get_node_mut(&node_id) else {
                warn!(%node_id, "Probe requested for unknown node");
                return;
            };

            node.query = trimmed_query;
            node.prompt_override = prompt_override.filter(|s| !s.trim().is_empty());
            node.status = NodeStatus::Queued;
            node.probe_reason = None;
            node.asymmetry_flag = None;
            node.findings.clear();
            node.sources.clear();
            node.suggested_branches.clear();
            (node.clone(), pruned_ids)
        };

        for child_id in pruned_children {
            self.emit(EngineBroadcast::NodePruned { node_id: child_id });
        }

        self.emit(EngineBroadcast::NodeUpdated {
            node_id,
            status: NodeStatus::Queued,
            node: maybe_node.clone(),
        });
        self.spawn_node_explore(maybe_node);
    }

    async fn prune_node(&self, node_id: Uuid) {
        let target_ids = {
            let graph = self.graph.read().await;
            if graph.get_node(&node_id).is_none() {
                warn!(%node_id, "Prune requested for unknown node");
                return;
            }
            let mut ids = vec![node_id];
            ids.extend(graph.descendants(&node_id));
            ids
        };

        for id in &target_ids {
            self.cancel_token(id).await;
        }

        let mut pruned_now = Vec::new();
        {
            let mut graph = self.graph.write().await;
            for id in target_ids {
                if let Some(node) = graph.get_node_mut(&id) {
                    if node.status != NodeStatus::Pruned {
                        node.status = NodeStatus::Pruned;
                        pruned_now.push(id);
                    }
                }
            }
        }

        for id in pruned_now {
            self.emit(EngineBroadcast::NodePruned { node_id: id });
        }
    }

    async fn cancel_token(&self, node_id: &Uuid) {
        let mut tokens = self.active_tokens.lock().await;
        if let Some(token) = tokens.remove(node_id) {
            token.cancel();
        }
    }

    async fn cancel_all_tokens(&self) {
        let mut tokens = self.active_tokens.lock().await;
        for (_, token) in tokens.drain() {
            token.cancel();
        }
    }

    fn spawn_node_explore(&self, node: KnowledgeNode) {
        let coordinator = self.clone();
        let node_id = node.id;
        let token = CancellationToken::new();

        tokio::spawn(async move {
            {
                let mut tokens = coordinator.active_tokens.lock().await;
                if let Some(prev) = tokens.insert(node_id, token.clone()) {
                    prev.cancel();
                }
            }

            tokio::select! {
                _ = token.cancelled() => {
                    debug!(%node_id, "Node explore cancelled");
                }
                _ = coordinator.run_node_explore(node, token.clone()) => {}
            }

            let mut tokens = coordinator.active_tokens.lock().await;
            tokens.remove(&node_id);
        });
    }

    /// Bounded per-node exploration pipeline:
    /// `Searching` (Query Matrix + MetaSearch + Frontier) ->
    /// `Scraping` (Bounded Fetch + `lol_html` + SHA-256 + Depth-1 Citation Hop + 5 Circuit Breakers) ->
    /// `Complete` (Claim Extraction + 50/50 Equalizer + Cascaded PRF + 4-Stage Orthogonality Gate).
    async fn run_node_explore(&self, node: KnowledgeNode, cancel_token: CancellationToken) {
        let node_id = node.id;
        let cfg = *self.session_config.read().await;

        // Phase 1: Searching
        if !self.transition_status(node_id, NodeStatus::Searching).await {
            return;
        }

        let search_client = MetaSearchClient::new(&self.config.search_endpoint);
        let mut frontier = FrontierGuard::new(DEFAULT_DOMAIN_CEILING);
        let mut probe = SearchProbe::new(node_id, node.query.clone(), node.slot, MAX_CRAWL_HOPS)
            .with_min_quota_docs(cfg.max_sources);

        let query_matrix = MetaSearchClient::build_query_matrix(
            &node.query,
            node.slot,
            node.prompt_override.as_deref(),
        );

        let macro_facets = if node.depth == 0 {
            search_client.fetch_facets(&node.query).await
        } else {
            Vec::new()
        };

        let mut serp_batches = Vec::with_capacity(query_matrix.len());
        let per_query_limit = cfg.max_sources.max(3);

        for q in &query_matrix {
            if cancel_token.is_cancelled() {
                return;
            }
            serp_batches.push(search_client.search(q, per_query_limit).await);
        }

        // Interleave results round-robin across query perspectives (Slot/Exploratory, Bull, Bear)
        // so bounded crawls don't exhaust `max_sources` on the first query alone.
        let mut page_queue: VecDeque<PageNode> = VecDeque::new();
        let mut seen_serp_urls = HashSet::new();
        let max_batch_len = serp_batches.iter().map(Vec::len).max().unwrap_or(0);
        for idx in 0..max_batch_len {
            for batch in &serp_batches {
                let Some(entry) = batch.get(idx) else {
                    continue;
                };
                if seen_serp_urls.insert(entry.url.clone()) && frontier.allow_url(&entry.url) {
                    let domain = FrontierGuard::extract_root_domain(&entry.url);
                    page_queue.push_back(PageNode::new(
                        entry.url.clone(),
                        domain,
                        entry.title.clone(),
                        entry.snippet.clone(),
                        0,
                        None,
                    ));
                }
            }
        }

        // Phase 2: Scraping & Cleaning (bounded per-node PageNode pass)
        if !self.transition_status(node_id, NodeStatus::Scraping).await {
            return;
        }

        let mut accepted_docs: Vec<ScrapedDocument> = Vec::new();
        let mut subthreshold_docs: Vec<(ScrapedDocument, SourceMetadata)> = Vec::new();
        let mut collected_sources: Vec<SourceMetadata> = Vec::new();
        let mut collected_headings: Vec<String> = Vec::new();
        let mut seen_headings: HashSet<String> = HashSet::new();
        let mut terminal_reason: Option<String> = None;

        while let Some(mut page) = page_queue.pop_front() {
            if cancel_token.is_cancelled() || accepted_docs.len() >= cfg.max_sources {
                break;
            }

            let raw_html = match self
                .fetcher
                .fetch_page(&page.url, &self.fetch_semaphore, &cancel_token)
                .await
            {
                Ok(html) => html,
                Err(err) => {
                    debug!(url = %page.url, %err, "Failed to fetch candidate URL");
                    continue;
                }
            };

            let (clean_text, dom_sha256) = DomCleaner::sanitize_html(&raw_html);
            let wc = word_count(&clean_text);
            if wc < MIN_FALLBACK_WORDS {
                debug!(url = %page.url, wc, "Dropped thin content below minimum floor");
                continue;
            }

            let bm25_relevance = compute_bm25_relevance(&node.query, &clean_text);
            let minhash_sig = compute_minhash(&clean_text, 64);

            page.raw_dom_hash = dom_sha256.clone();
            page.clean_text = Some(clean_text.clone());

            let title = DomCleaner::extract_title(&raw_html)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| {
                    if page.title_hint.is_empty() {
                        page.domain.clone()
                    } else {
                        page.title_hint.clone()
                    }
                });

            let snippet: String = if !page.snippet_hint.is_empty() {
                page.snippet_hint.chars().take(240).collect()
            } else {
                clean_text.chars().take(240).collect()
            };

            let doc = ScrapedDocument {
                doc_id: page.id,
                node_id,
                url: page.url.to_string(),
                root_domain: page.domain.clone(),
                branch_query: node.query.clone(),
                facet_slot: node.slot,
                hop_depth: page.depth as u8,
                bm25_relevance,
                minhash_sig,
                dom_sha256: dom_sha256.clone(),
                clean_text: clean_text.clone(),
            };

            let breaker = probe.evaluate_circuit_breakers(&doc);
            if matches!(
                breaker,
                ProbeStatus::KilledDrift | ProbeStatus::ExhaustedSaturated
            ) {
                debug!(url = %page.url, ?breaker, bm25_relevance, "Circuit breaker rejected document");
                continue;
            }

            let source_meta = SourceMetadata {
                url: doc.url.clone(),
                domain: doc.root_domain.clone(),
                title,
                snippet,
                dom_sha256,
                hop_depth: doc.hop_depth,
            };

            for heading in DomCleaner::extract_headings(&raw_html) {
                if seen_headings.insert(heading.to_ascii_lowercase()) {
                    collected_headings.push(heading);
                }
                if collected_headings.len() >= 24 {
                    break;
                }
            }

            if wc >= self.config.min_quality_words {
                accepted_docs.push(doc);
                collected_sources.push(source_meta);
                self.update_node_sources(node_id, collected_sources.clone())
                    .await;
            } else {
                subthreshold_docs.push((doc, source_meta));
            }

            // Branching Gate: Depth 0 pages can harvest up to 2 primary evidence citations (Depth 1).
            if page.depth == 0
                && !breaker.is_terminal_stop()
                && accepted_docs.len() + page_queue.len() < cfg.max_sources * 2
            {
                let citations =
                    DomCleaner::harvest_citation_links_with_base(&raw_html, Some(&page.url));
                let mut added_citations = 0usize;
                for cit_url in citations {
                    if added_citations >= MAX_CITATIONS_PER_PAGE {
                        break;
                    }
                    if frontier.allow_url(&cit_url) {
                        let domain = FrontierGuard::extract_root_domain(&cit_url);
                        page_queue.push_back(PageNode::new(
                            cit_url,
                            domain,
                            String::new(),
                            String::new(),
                            1,
                            Some(page.id),
                        ));
                        added_citations += 1;
                    }
                }
            }

            if breaker.is_terminal_stop() {
                terminal_reason = Some(breaker.as_label().to_string());
                break;
            }
        }

        // Promote sub-threshold fallback docs if zero pages cleared the full 250-word bar
        // (e.g., concise abstracts or paywalled landing summaries).
        if accepted_docs.is_empty() && !subthreshold_docs.is_empty() {
            for (doc, meta) in subthreshold_docs.into_iter().take(cfg.max_sources) {
                accepted_docs.push(doc);
                collected_sources.push(meta);
            }
        }

        let probe_reason = terminal_reason.or_else(|| Some(probe.status.as_label().to_string()));

        // Save raw text dump to disk (`data/raw/{node_id}.txt`)
        self.storage.write_raw_dump(&node, &accepted_docs).await;

        if cancel_token.is_cancelled() {
            return;
        }

        // Phase 3: Claim Extraction, 50/50 Perspective Equalizer, & Ollama/Orthogonal Branch Planning
        let raw_claims = if self.config.use_ollama {
            ClaimExtractor::extract_via_slm_with_client(&accepted_docs, 10, &self.ollama).await
        } else {
            ClaimExtractor::extract_algorithmic(&accepted_docs, 10)
        };
        if cancel_token.is_cancelled() {
            return;
        }
        let eq_report = PerspectiveEqualizer::balance_claims_with_report(raw_claims, 6);

        let (ancestry, existing_topics) = {
            let graph = self.graph.read().await;
            let ancestry = graph.ancestry_path(&node_id);
            let existing_topics = graph
                .all_nodes()
                .into_iter()
                .filter(|n| n.id != node_id && n.status != NodeStatus::Pruned)
                .map(|n| n.topic)
                .collect::<Vec<_>>();
            (ancestry, existing_topics)
        };

        let source_titles: Vec<String> = collected_sources
            .iter()
            .map(|s| s.title.clone())
            .filter(|t| !t.trim().is_empty())
            .collect();

        let branch_ctx = BranchContext {
            node: &node,
            ancestry: &ancestry,
            existing_topics: &existing_topics,
            docs: &accepted_docs,
            claims: &eq_report.claims,
            headings: &collected_headings,
            source_titles: &source_titles,
            macro_facets: &macro_facets,
            target_count: DEFAULT_BRANCH_COUNT,
        };
        let branches = self.branch_planner.propose_branches(&branch_ctx).await;
        if cancel_token.is_cancelled() {
            return;
        }

        let completed_node = {
            let mut graph = self.graph.write().await;
            let Some(stored) = graph.get_node_mut(&node_id) else {
                return;
            };
            if stored.status == NodeStatus::Pruned {
                return;
            }
            stored.status = NodeStatus::Complete;
            stored.probe_reason = probe_reason;
            stored.asymmetry_flag = eq_report.asymmetry_flag;
            stored.findings = eq_report.claims;
            stored.suggested_branches = branches.clone();
            stored.sources = collected_sources;
            stored.clone()
        };

        self.storage.write_node_summary(&completed_node).await;

        self.emit(EngineBroadcast::NodeUpdated {
            node_id,
            status: NodeStatus::Complete,
            node: completed_node.clone(),
        });

        // Materialize proposed child branches if depth budget allows.
        if completed_node.depth < cfg.max_depth && !branches.is_empty() {
            let mut proposed_children = Vec::with_capacity(branches.len());
            {
                let mut graph = self.graph.write().await;
                for branch in &branches {
                    let child = KnowledgeNode {
                        id: Uuid::new_v4(),
                        parent_id: Some(completed_node.id),
                        depth: completed_node.depth + 1,
                        topic: branch.topic.clone(),
                        query: branch.query.clone(),
                        slot: branch.slot,
                        status: NodeStatus::Proposed,
                        prompt_override: None,
                        probe_reason: None,
                        asymmetry_flag: None,
                        findings: Vec::new(),
                        suggested_branches: Vec::new(),
                        sources: Vec::new(),
                    };
                    graph.insert_node(child.clone());
                    proposed_children.push((child, branch.clone()));
                }
            }

            for (child, _) in &proposed_children {
                self.emit(EngineBroadcast::NodeAdded {
                    node: child.clone(),
                });
            }

            if cfg.mode == ExecutionMode::AutonomousFree {
                let policy = SteeringPolicy::new(cfg.max_depth, DEFAULT_NOVELTY_THRESHOLD);
                let selected = policy.select_auto_branches(completed_node.depth, &branches);
                for chosen in selected {
                    if let Some((child, _)) = proposed_children
                        .iter()
                        .find(|(c, _)| c.query == chosen.query && c.slot == chosen.slot)
                    {
                        self.explore_node(child.id).await;
                    }
                }
            }
        }
    }

    async fn transition_status(&self, node_id: Uuid, status: NodeStatus) -> bool {
        let maybe_node = {
            let mut graph = self.graph.write().await;
            let Some(node) = graph.get_node_mut(&node_id) else {
                return false;
            };
            if node.status == NodeStatus::Pruned {
                return false;
            }
            node.status = status;
            node.clone()
        };

        self.emit(EngineBroadcast::NodeUpdated {
            node_id,
            status,
            node: maybe_node,
        });
        true
    }

    async fn update_node_sources(&self, node_id: Uuid, sources: Vec<SourceMetadata>) {
        let maybe_node = {
            let mut graph = self.graph.write().await;
            let Some(node) = graph.get_node_mut(&node_id) else {
                return;
            };
            if node.status == NodeStatus::Pruned {
                return;
            }
            node.sources = sources;
            node.clone()
        };

        self.emit(EngineBroadcast::NodeUpdated {
            node_id,
            status: maybe_node.status,
            node: maybe_node,
        });
    }

    fn emit(&self, event: EngineBroadcast) {
        // Ignore SendError when no WebSocket clients are currently subscribed.
        let _ = self.broadcast_tx.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::{get, post}, Json, Router};
    use ddr_knowledge::ollama::is_thinking_model;
    use ddr_protocol::Polarity;

    #[tokio::test]
    async fn start_and_prune_lifecycle() {
        let (tx, mut rx) = broadcast::channel(32);
        let cfg = CoordinatorConfig {
            search_endpoint: String::new(),
            data_dir: None,
            use_ollama: false,
            ollama_url: String::new(),
            ollama_model: None,
            max_concurrent_fetches: 2,
            min_quality_words: 50,
        };
        let coordinator = ResearchCoordinator::with_config(tx, cfg);

        coordinator
            .handle_action(ClientAction::Start {
                topic: "solid state batteries".into(),
                max_depth: 1,
                max_sources: 3,
                mode: ExecutionMode::InteractiveSteered,
            })
            .await;

        let first = rx.recv().await.expect("expected NodeAdded broadcast");
        let root_id = match first {
            EngineBroadcast::NodeAdded { node } => {
                assert_eq!(node.status, NodeStatus::Queued);
                assert_eq!(node.depth, 0);
                node.id
            }
            other => panic!("unexpected first broadcast: {other:?}"),
        };

        coordinator
            .handle_action(ClientAction::Prune { node_id: root_id })
            .await;

        let graph = coordinator.graph.read().await;
        assert_eq!(
            graph.get_node(&root_id).map(|n| n.status),
            Some(NodeStatus::Pruned)
        );
    }

    #[tokio::test]
    async fn branch_planner_calls_ollama_with_grounding_and_filters_duplicates() {
        let seen_prompts = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let seen_ref = Arc::clone(&seen_prompts);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ollama");
        let addr = listener.local_addr().unwrap();

        let app = Router::new()
            .route(
                "/api/tags",
                get(|| async {
                    Json(serde_json::json!({
                        "models": [
                            { "name": "qwen3:14b" }
                        ]
                    }))
                }),
            )
            .route(
                "/api/generate",
                post(move |Json(payload): Json<serde_json::Value>| {
                    let seen = Arc::clone(&seen_ref);
                    async move {
                        seen.lock().await.push(payload);
                        let inner = serde_json::json!({
                            "branches": [
                                {
                                    "topic": "Solid-state batteries",
                                    "query": "solid state batteries",
                                    "slot": "Exploratory",
                                    "significance_score": 0.99,
                                    "rationale": "Duplicate of current root node"
                                },
                                {
                                    "topic": "Sulfide Electrolyte Moisture Sensitivity",
                                    "query": "solid state battery sulfide electrolyte moisture degradation",
                                    "slot": "Mechanistic",
                                    "significance_score": 0.92,
                                    "rationale": "Explores chemical stability barrier"
                                },
                                {
                                    "topic": "Dry Coating Cell Economics",
                                    "query": "solid state battery dry electrode manufacturing cost",
                                    "slot": "Economic",
                                    "significance_score": 0.86,
                                    "rationale": "Evaluates factory yield and capex"
                                },
                                {
                                    "topic": "Cycle Life vs LFP",
                                    "query": "solid state battery cycle life compared LFP",
                                    "slot": "Comparative",
                                    "significance_score": 0.81,
                                    "rationale": "Benchmarks longevity against incumbents"
                                }
                            ]
                        });
                        Json(serde_json::json!({ "response": inner.to_string() }))
                    }
                }),
            );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let planner = BranchPlanner::new(true, format!("http://{addr}"), None);
        let root_node = KnowledgeNode {
            id: Uuid::new_v4(),
            parent_id: None,
            depth: 0,
            topic: "Solid-state batteries".into(),
            query: "solid state batteries".into(),
            slot: FacetSlot::Exploratory,
            status: NodeStatus::Scraping,
            prompt_override: None,
            probe_reason: None,
            asymmetry_flag: None,
            findings: Vec::new(),
            suggested_branches: Vec::new(),
            sources: Vec::new(),
        };
        let claim = AtomicClaim {
            id: Uuid::new_v4(),
            source_url: "https://example.edu/paper".into(),
            dom_sha256: "a".repeat(64),
            subject: "Sulfide".into(),
            statement: "Sulfide electrolytes suffer moisture degradation.".into(),
            polarity: Polarity::Bear,
            confidence: 0.9,
            cluster_id: None,
            is_selected: true,
        };
        let headings = vec!["Moisture Sensitivity".to_string(), "Dry Electrode Cost".to_string()];
        let titles = vec!["Solid State Review".to_string()];
        let facets = vec!["solid state batteries cost".to_string()];
        let ctx = BranchContext {
            node: &root_node,
            ancestry: std::slice::from_ref(&root_node),
            existing_topics: &[],
            docs: &[],
            claims: std::slice::from_ref(&claim),
            headings: &headings,
            source_titles: &titles,
            macro_facets: &facets,
            target_count: 3,
        };

        let branches = planner.propose_branches(&ctx).await;
        assert_eq!(branches.len(), 3);
        assert!(
            !branches
                .iter()
                .any(|b| b.topic.eq_ignore_ascii_case("Solid-state batteries")),
            "must filter duplicate of current root node"
        );
        assert!(branches
            .iter()
            .any(|b| b.topic == "Sulfide Electrolyte Moisture Sensitivity"));
        assert!(branches.iter().any(|b| b.topic == "Dry Coating Cell Economics"));
        assert!(branches.iter().any(|b| b.topic == "Cycle Life vs LFP"));

        let captured = seen_prompts.lock().await;
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0]["model"], "qwen3:14b");
        assert_eq!(captured[0]["think"], false);
        let prompt_str = captured[0]["prompt"].as_str().unwrap();
        assert!(prompt_str.contains("Moisture Sensitivity"));
        assert!(prompt_str.contains("Sulfide electrolytes suffer moisture degradation."));

        server.abort();
    }

    #[tokio::test]
    async fn branch_planner_falls_back_when_ollama_unreachable() {
        let planner = BranchPlanner::new(true, "http://127.0.0.1:9".into(), Some("qwen3:14b".into()));
        let root_node = KnowledgeNode {
            id: Uuid::new_v4(),
            parent_id: None,
            depth: 0,
            topic: "Solid-state batteries".into(),
            query: "solid state batteries".into(),
            slot: FacetSlot::Exploratory,
            status: NodeStatus::Scraping,
            prompt_override: None,
            probe_reason: None,
            asymmetry_flag: None,
            findings: Vec::new(),
            suggested_branches: Vec::new(),
            sources: Vec::new(),
        };
        let doc = ScrapedDocument {
            doc_id: Uuid::new_v4(),
            node_id: root_node.id,
            url: "https://example.org/tech".into(),
            root_domain: "example.org".into(),
            branch_query: "solid state batteries".into(),
            facet_slot: FacetSlot::Exploratory,
            hop_depth: 0,
            bm25_relevance: 0.85,
            minhash_sig: compute_minhash("solid state batteries", 64),
            dom_sha256: "b".repeat(64),
            clean_text: "Sulfide electrolytes enable high ionic conductivity in prototype solid state batteries. \
                         Dendrite propagation penetrates grain boundaries at elevated current density. \
                         Ceramic separator sintering raises manufacturing cost in automotive lines."
                .into(),
        };
        let ctx = BranchContext {
            node: &root_node,
            ancestry: std::slice::from_ref(&root_node),
            existing_topics: &[],
            docs: std::slice::from_ref(&doc),
            claims: &[],
            headings: &[],
            source_titles: &[],
            macro_facets: &["solid state batteries thermal safety".into()],
            target_count: 3,
        };

        let branches = planner.propose_branches(&ctx).await;
        assert!(!branches.is_empty(), "must fall back to algorithmic discovery");
    }

    #[tokio::test]
    async fn branch_planner_retries_without_think_on_400_and_parses_fenced_json() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;

        let calls = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let calls_ref = Arc::clone(&calls);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ollama");
        let addr = listener.local_addr().unwrap();

        let app = Router::new().route(
            "/api/generate",
            post(move |Json(payload): Json<serde_json::Value>| {
                let calls = Arc::clone(&calls_ref);
                async move {
                    calls.lock().await.push(payload.clone());
                    if payload.get("think").is_some() {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(serde_json::json!({ "error": "model does not support thinking" })),
                        )
                            .into_response();
                    }
                    let fenced = "Here is the JSON:\n```json\n{\n  \"branches\": [\n    {\"topic\": \"Grid Battery Capex\", \"query\": \"sodium ion battery grid storage capex\", \"slot\": \"Economic\", \"significance_score\": 0.89},\n    {\"topic\": \"Low Temp Discharge\", \"query\": \"sodium ion cold temperature discharge curve\", \"slot\": \"Quantitative\", \"significance_score\": 0.84}\n  ]\n}\n```";
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({ "response": fenced })),
                    )
                        .into_response()
                }
            }),
        );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let planner = BranchPlanner::new(
            true,
            format!("http://{addr}"),
            Some("qwen3-custom:latest".into()),
        );
        let node = KnowledgeNode {
            id: Uuid::new_v4(),
            parent_id: None,
            depth: 0,
            topic: "Sodium-ion batteries".into(),
            query: "sodium ion batteries".into(),
            slot: FacetSlot::Exploratory,
            status: NodeStatus::Scraping,
            prompt_override: None,
            probe_reason: None,
            asymmetry_flag: None,
            findings: Vec::new(),
            suggested_branches: Vec::new(),
            sources: Vec::new(),
        };
        let ctx = BranchContext {
            node: &node,
            ancestry: std::slice::from_ref(&node),
            existing_topics: &[],
            docs: &[],
            claims: &[],
            headings: &[],
            source_titles: &[],
            macro_facets: &[],
            target_count: 2,
        };

        let branches = planner.propose_branches(&ctx).await;
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0].topic, "Grid Battery Capex");
        assert_eq!(branches[1].topic, "Low Temp Discharge");

        let recorded = calls.lock().await;
        assert_eq!(recorded.len(), 2, "must retry once without think after HTTP 400");
        assert_eq!(recorded[0]["think"], false);
        assert!(recorded[1].get("think").is_none());

        server.abort();
    }

    #[tokio::test]
    async fn branch_planner_blocks_ancestry_existing_topics_and_tops_up_shared_domain_terms() {
        let captured_prompt = Arc::new(Mutex::new(String::new()));
        let prompt_ref = Arc::clone(&captured_prompt);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ollama");
        let addr = listener.local_addr().unwrap();

        let app = Router::new().route(
            "/api/generate",
            post(move |Json(payload): Json<serde_json::Value>| {
                let cap = Arc::clone(&prompt_ref);
                async move {
                    *cap.lock().await = payload["prompt"].as_str().unwrap_or("").to_string();
                    let inner = serde_json::json!({
                        "branches": [
                            {
                                "topic": "Solid-state batteries",
                                "query": "solid state batteries overview",
                                "slot": "Exploratory",
                                "significance_score": 0.95
                            },
                            {
                                "topic": "Already Explored Sibling",
                                "query": "solid state sibling query",
                                "slot": "Economic",
                                "significance_score": 0.94
                            },
                            {
                                "topic": "Sulfide Electrolyte Moisture Risk",
                                "query": "solid state sulfide electrolyte moisture degradation",
                                "slot": "Mechanistic",
                                "significance_score": 0.90
                            },
                            {
                                "topic": "Oxide Electrolyte Sintering",
                                "query": "solid state oxide electrolyte sintering temperature",
                                "slot": "Quantitative",
                                "significance_score": 0.85
                            },
                            {
                                "topic": "Dry Electrode Yield Curve",
                                "query": "solid state dry electrode manufacturing yield",
                                "slot": "Economic",
                                "significance_score": 0.80
                            }
                        ]
                    });
                    Json(serde_json::json!({ "response": inner.to_string() }))
                }
            }),
        );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let root_node = KnowledgeNode {
            id: Uuid::new_v4(),
            parent_id: None,
            depth: 0,
            topic: "Solid-state batteries".into(),
            query: "solid state batteries".into(),
            slot: FacetSlot::Exploratory,
            status: NodeStatus::Complete,
            prompt_override: None,
            probe_reason: None,
            asymmetry_flag: None,
            findings: Vec::new(),
            suggested_branches: Vec::new(),
            sources: Vec::new(),
        };
        let child_node = KnowledgeNode {
            id: Uuid::new_v4(),
            parent_id: Some(root_node.id),
            depth: 1,
            topic: "Electrolyte Chemistry".into(),
            query: "solid state electrolyte chemistry".into(),
            slot: FacetSlot::Mechanistic,
            status: NodeStatus::Scraping,
            prompt_override: Some("focus on ceramic vs sulfide stability".into()),
            probe_reason: None,
            asymmetry_flag: None,
            findings: Vec::new(),
            suggested_branches: Vec::new(),
            sources: Vec::new(),
        };
        let existing = vec!["Already Explored Sibling".to_string()];
        let ancestry = vec![root_node.clone(), child_node.clone()];
        let ctx = BranchContext {
            node: &child_node,
            ancestry: &ancestry,
            existing_topics: &existing,
            docs: &[],
            claims: &[],
            headings: &[],
            source_titles: &["Journal of Solid State Ionics".into()],
            macro_facets: &[],
            target_count: 3,
        };

        let planner = BranchPlanner::new(true, format!("http://{addr}"), Some("llama3.2".into()));
        let branches = planner.propose_branches(&ctx).await;

        assert_eq!(branches.len(), 3);
        let topics: Vec<&str> = branches.iter().map(|b| b.topic.as_str()).collect();
        assert!(!topics.contains(&"Solid-state batteries"));
        assert!(!topics.contains(&"Already Explored Sibling"));
        assert!(topics.contains(&"Sulfide Electrolyte Moisture Risk"));
        assert!(topics.contains(&"Oxide Electrolyte Sintering"));
        assert!(topics.contains(&"Dry Electrode Yield Curve"));

        let prompt = captured_prompt.lock().await.clone();
        assert!(prompt.contains("Research Trail: Solid-state batteries -> Electrolyte Chemistry"));
        assert!(prompt.contains("User Probe Focus Override: focus on ceramic vs sulfide stability"));
        assert!(prompt.contains("Already Explored Sibling"));
        assert!(prompt.contains("Journal of Solid State Ionics"));

        server.abort();
    }

    #[test]
    fn branch_planner_helpers_cover_parsing_cleaning_and_slot_fallback() {
        assert!(is_thinking_model("qwen3:14b"));
        assert!(is_thinking_model("DeepSeek-R1:8b"));
        assert!(!is_thinking_model("qwen2.5:7b"));

        assert_eq!(clean_phrase("  \"*Hello   World*\"  ", 20), "Hello World");
        assert_eq!(clean_phrase("abcdefgh", 4), "abcd");

        assert_eq!(
            parse_facet_slot("Economic", "x", ""),
            FacetSlot::Economic
        );
        assert_eq!(
            parse_facet_slot("unknown", "Unit Cost Breakdown", "manufacturing margin"),
            FacetSlot::Economic
        );

        let root_tokens: HashSet<String> = tokenize_content("solid state battery").into_iter().collect();
        let a = SuggestedBranch {
            topic: "Sulfide Electrolyte Stability".into(),
            query: "solid state battery sulfide electrolyte stability".into(),
            slot: FacetSlot::Mechanistic,
            significance_score: 0.9,
        };
        let b = SuggestedBranch {
            topic: "Oxide Electrolyte Sintering".into(),
            query: "solid state battery oxide electrolyte sintering".into(),
            slot: FacetSlot::Quantitative,
            significance_score: 0.85,
        };
        let overlap = token_overlap_ratio(&b, &[a], &root_tokens);
        assert!(overlap > 0.0 && overlap < 0.55);
    }

    #[tokio::test]
    async fn coordinator_ignores_invalid_actions_clamps_limits_and_resets() {
        let (tx, mut rx) = broadcast::channel(32);
        let cfg = CoordinatorConfig {
            search_endpoint: String::new(),
            data_dir: None,
            use_ollama: false,
            ollama_url: String::new(),
            ollama_model: None,
            max_concurrent_fetches: 2,
            min_quality_words: 50,
        };
        let coordinator = ResearchCoordinator::with_config(tx, cfg);

        // Empty topic must be ignored
        coordinator
            .handle_action(ClientAction::Start {
                topic: "   ".into(),
                max_depth: 2,
                max_sources: 3,
                mode: ExecutionMode::InteractiveSteered,
            })
            .await;
        assert!(coordinator.graph.read().await.all_nodes().is_empty());

        // Unknown node Explore & empty Probe must be ignored without panics
        let missing_id = Uuid::new_v4();
        coordinator
            .handle_action(ClientAction::Explore { node_id: missing_id })
            .await;
        coordinator
            .handle_action(ClientAction::Probe {
                node_id: missing_id,
                custom_query: "   ".into(),
                prompt_override: None,
            })
            .await;

        // Oversized limits clamp to [1..=5] depth and [1..=15] sources
        coordinator
            .handle_action(ClientAction::Start {
                topic: "Geothermal".into(),
                max_depth: 99,
                max_sources: 99,
                mode: ExecutionMode::AutonomousFree,
            })
            .await;
        {
            let sc = *coordinator.session_config.read().await;
            assert_eq!(sc.max_depth, 5);
            assert_eq!(sc.max_sources, 15);
            assert_eq!(sc.mode, ExecutionMode::AutonomousFree);
        }

        // Consume initial NodeAdded, then verify Reset clears graph and emits GraphSnapshot
        let _ = rx.recv().await.expect("expected NodeAdded");
        coordinator.handle_action(ClientAction::Reset).await;

        assert!(coordinator.graph.read().await.all_nodes().is_empty());
        let mut saw_empty_snapshot = false;
        while let Ok(ev) = rx.try_recv() {
            if let EngineBroadcast::GraphSnapshot { nodes, .. } = ev {
                assert!(nodes.is_empty());
                saw_empty_snapshot = true;
            }
        }
        assert!(saw_empty_snapshot, "Reset must broadcast empty GraphSnapshot");
    }

    #[tokio::test]
    async fn coordinator_interleaves_query_matrix_sources() {
        use axum::extract::Query;
        use axum::response::Html;

        #[derive(serde::Deserialize)]
        struct Q {
            q: String,
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_search = base_url.clone();

        let app = Router::new()
            .route(
                "/search",
                get(move |Query(params): Query<Q>| {
                    let base = base_search.clone();
                    async move {
                        let results = if params.q.contains("advantages") {
                            vec![serde_json::json!({
                                "url": format!("{base}/bull"),
                                "title": "Bull Source",
                                "content": "Geothermal baseload advantages."
                            })]
                        } else if params.q.contains("limitations") {
                            vec![serde_json::json!({
                                "url": format!("{base}/bear"),
                                "title": "Bear Source",
                                "content": "Geothermal drilling risks."
                            })]
                        } else {
                            vec![
                                serde_json::json!({
                                    "url": format!("{base}/main1"),
                                    "title": "Main Source 1",
                                    "content": "Geothermal overview."
                                }),
                                serde_json::json!({
                                    "url": format!("{base}/main2"),
                                    "title": "Main Source 2",
                                    "content": "Geothermal overview 2."
                                }),
                            ]
                        };
                        Json(serde_json::json!({ "results": results }))
                    }
                }),
            )
            .route(
                "/main1",
                get(|| async {
                    Html("<article><p>Geothermal power extracts terrestrial thermal energy continuously across twenty four hours with ninety percent capacity factor in modern binary cycle power plants using deep production wells and closed heat exchangers for reliable renewable baseload electricity generation.</p></article>".to_string())
                }),
            )
            .route(
                "/main2",
                get(|| async {
                    Html("<article><p>Geothermal reservoirs require deep well drilling and binary heat exchangers for baseload generation across volcanic rift basins and sedimentary aquifers where subsurface permeability enables sustained steam or hot brine extraction over decades of plant operation.</p></article>".to_string())
                }),
            )
            .route(
                "/bull",
                get(|| async {
                    Html("<article><p>Geothermal power plants deliver ninety five percent uptime and forty megawatts of firm clean energy output independent of seasonal weather fluctuations, providing predictable dispatchable electricity and industrial district heating capacity for modern regional grids.</p></article>".to_string())
                }),
            )
            .route(
                "/bear",
                get(|| async {
                    Html("<article><p>Geothermal drilling faces ten million dollar per well cost overruns, subsurface permeability uncertainty, and induced seismicity bottlenecks when high pressure fluid stimulation fractures deep crystalline rock formations near populated fault zones.</p></article>".to_string())
                }),
            );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (tx, mut rx) = broadcast::channel(64);
        let cfg = CoordinatorConfig {
            search_endpoint: base_url,
            data_dir: None,
            use_ollama: false,
            ollama_url: String::new(),
            ollama_model: None,
            max_concurrent_fetches: 2,
            min_quality_words: 15,
        };
        let coordinator = ResearchCoordinator::with_config(tx, cfg);
        coordinator
            .handle_action(ClientAction::Start {
                topic: "geothermal power".into(),
                max_depth: 1,
                max_sources: 2,
                mode: ExecutionMode::InteractiveSteered,
            })
            .await;

        let mut completed_node = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(EngineBroadcast::NodeUpdated {
                status: NodeStatus::Complete,
                node,
                ..
            })) = tokio::time::timeout(std::time::Duration::from_millis(150), rx.recv()).await
            {
                if node.depth == 0 {
                    completed_node = Some(node);
                    break;
                }
            }
        }

        let node = completed_node.expect("root node should complete");
        let urls: Vec<&str> = node.sources.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(urls.len(), 2, "should gather 2 sources across interleaved perspectives");
        assert!(urls.iter().any(|u| u.ends_with("/main1")));
        assert!(
            urls.iter().any(|u| u.ends_with("/bull")),
            "interleaving must pick Bull query result before exhausting main2; got {urls:?}"
        );

        server.abort();
    }
}
