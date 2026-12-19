use crate::ollama::{json_f32, json_str, json_usize, OllamaClient};
use ddr_crawler::metrics::tokenize_content;
use ddr_crawler::ScrapedDocument;
use ddr_protocol::{AtomicClaim, Polarity};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use tracing::{info, warn};
use uuid::Uuid;

const BULL_CUES: &[&str] = &[
    "advantage",
    "advantages",
    "breakthrough",
    "breakthroughs",
    "improve",
    "improved",
    "improves",
    "improvement",
    "superior",
    "faster",
    "higher",
    "record",
    "growth",
    "promising",
    "efficient",
    "efficiency",
    "milestone",
    "commercial",
    "outperform",
    "outperforms",
    "benefit",
    "benefits",
    "safer",
    "safety",
    "longer",
    "scalable",
    "innovation",
    "achieved",
    "exceeds",
    "enables",
    "eliminates",
    "solves",
    "doubles",
    "triples",
    "strong",
    "leading",
    "resilient",
    "viable",
];

const BEAR_CUES: &[&str] = &[
    "fail",
    "failed",
    "failure",
    "failures",
    "risk",
    "risks",
    "bottleneck",
    "bottlenecks",
    "degradation",
    "degrade",
    "degrades",
    "limitation",
    "limitations",
    "limited",
    "expensive",
    "costly",
    "lawsuit",
    "lawsuits",
    "litigation",
    "recall",
    "hazard",
    "hazards",
    "danger",
    "challenge",
    "challenges",
    "obstacle",
    "criticism",
    "criticized",
    "delay",
    "delays",
    "shortage",
    "shortages",
    "dendrite",
    "dendrites",
    "cracking",
    "instability",
    "unstable",
    "slower",
    "worse",
    "barrier",
    "barriers",
    "vulnerability",
    "concern",
    "concerns",
    "problem",
    "problems",
    "drawback",
    "drawbacks",
    "deficit",
    "decline",
    "however",
    "despite",
    "prevent",
    "prevents",
    "prohibitive",
    "flaw",
    "flaws",
    "penalty",
];

const NOISE_PATTERNS: &[&str] = &[
    "cookie",
    "all rights reserved",
    "privacy policy",
    "terms of service",
    "subscribe",
    "sign in",
    "sign up",
    "javascript",
    "click here",
    "read more",
    "advertisement",
];

#[derive(Clone)]
struct CandidateSentence {
    doc_idx: usize,
    sentence: String,
    tokens: Vec<String>,
    score: f32,
    polarity: Polarity,
    confidence: f32,
    subject: String,
}

fn split_sentences(text: &str) -> Vec<String> {
    static SENT_RE: OnceLock<Regex> = OnceLock::new();
    let re = SENT_RE.get_or_init(|| Regex::new(r"(?m)(?:\r?\n)+|[.!?]+\s+").expect("valid regex"));

    re.split(text)
        .map(str::trim)
        .filter(|s| {
            let len = s.len();
            let words = s.split_whitespace().count();
            let lower = s.to_ascii_lowercase();
            (40..=340).contains(&len)
                && words >= 6
                && !NOISE_PATTERNS.iter().any(|p| lower.contains(p))
        })
        .map(|s| {
            if s.ends_with('.') || s.ends_with('!') || s.ends_with('?') {
                s.to_string()
            } else {
                format!("{s}.")
            }
        })
        .collect()
}

fn has_empirical_metric(sentence: &str) -> bool {
    static METRIC_RE: OnceLock<Regex> = OnceLock::new();
    let re = METRIC_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\$\s*\d+(?:[.,]\d+)?|\b\d+(?:[.,]\d+)?\s*(?:%|\b(?:percent|wh/kg|wh/l|mah|gwh|mwh|kwh|kw|mw|gw|ms|hz|ghz|gb|tb|kg|km|cycles|billion|million|thousand|times|x|°c|°f|kelvin|usd|eur|years?|months?)\b))")
            .expect("valid metric regex")
    });
    re.is_match(sentence)
}

fn has_hearst_predicate(sentence: &str) -> bool {
    let lower = sentence.to_ascii_lowercase();
    const PREDICATES: &[&str] = &[
        "demonstrated",
        "measured",
        "reported",
        "achieved",
        "reduced",
        "increased",
        "compared to",
        "caused by",
        "limited by",
        "results in",
        "outperforms",
        "degrades",
        "exhibits",
        "requires",
        "accounts for",
    ];
    PREDICATES.iter().any(|p| lower.contains(p))
}

/// Deterministically classifies a sentence into `Bull`, `Bear`, or `NeutralMetric`
/// and computes extraction confidence and a concise subject label.
pub fn classify_polarity(sentence: &str, query_hint: &str) -> (Polarity, f32, String) {
    let words: Vec<String> = sentence
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect();

    let bull_hits = words
        .iter()
        .filter(|w| BULL_CUES.contains(&w.as_str()))
        .count();
    let bear_hits = words
        .iter()
        .filter(|w| BEAR_CUES.contains(&w.as_str()))
        .count();
    let metric = has_empirical_metric(sentence);

    let polarity = if bear_hits > bull_hits {
        Polarity::Bear
    } else if bull_hits > bear_hits {
        Polarity::Bull
    } else if metric || bull_hits == 0 {
        Polarity::NeutralMetric
    } else {
        Polarity::Bull
    };

    let signal_strength = (bull_hits + bear_hits) as f32 * 0.08 + if metric { 0.14 } else { 0.0 };
    let confidence = (0.68 + signal_strength).clamp(0.60, 0.98);

    let subject_tokens: Vec<&str> = query_hint
        .split_whitespace()
        .filter(|w| w.len() > 2)
        .take(3)
        .collect();
    let subject = if subject_tokens.is_empty() {
        sentence
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        subject_tokens.join(" ")
    };

    (polarity, confidence, subject)
}

fn cosine_similarity(a: &[String], b: &[String]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut tf_a: HashMap<&str, f32> = HashMap::new();
    let mut tf_b: HashMap<&str, f32> = HashMap::new();
    for t in a {
        *tf_a.entry(t.as_str()).or_insert(0.0) += 1.0;
    }
    for t in b {
        *tf_b.entry(t.as_str()).or_insert(0.0) += 1.0;
    }

    let dot: f32 = tf_a
        .iter()
        .filter_map(|(k, v)| tf_b.get(k).map(|vb| v * vb))
        .sum();
    let norm_a: f32 = tf_a.values().map(|v| v * v).sum::<f32>().sqrt();
    let norm_b: f32 = tf_b.values().map(|v| v * v).sum::<f32>().sqrt();

    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        dot / (norm_a * norm_b)
    }
}

/// Extracts atomic factual assertions and empirical benchmarks from scraped documents.
/// Supports both Pure Algorithmic extraction (LexRank + MMR + Hearst/Regex) and Local Micro-SLM JSON extraction.
pub struct ClaimExtractor;

impl ClaimExtractor {
    /// Pure classical extraction (0% hallucination): LexRank consensus + numerical regex gates + MMR.
    pub fn extract_algorithmic(docs: &[ScrapedDocument], max_claims: usize) -> Vec<AtomicClaim> {
        if docs.is_empty() || max_claims == 0 {
            return Vec::new();
        }

        let mut candidates = Vec::new();
        let mut seen_sentences = HashSet::new();

        for (doc_idx, doc) in docs.iter().enumerate() {
            let query_tokens: HashSet<String> =
                tokenize_content(&doc.branch_query).into_iter().collect();

            for sent in split_sentences(&doc.clean_text) {
                let norm_key = sent.to_ascii_lowercase();
                if !seen_sentences.insert(norm_key) {
                    continue;
                }
                let tokens = tokenize_content(&sent);
                if tokens.len() < 4 {
                    continue;
                }

                let overlap_count = tokens
                    .iter()
                    .filter(|t| query_tokens.contains(t.as_str()))
                    .count();
                let query_overlap = if query_tokens.is_empty() {
                    0.0
                } else {
                    overlap_count as f32 / query_tokens.len() as f32
                };

                let metric_bonus = if has_empirical_metric(&sent) { 0.35 } else { 0.0 };
                let hearst_bonus = if has_hearst_predicate(&sent) { 0.15 } else { 0.0 };
                let doc_bm25_bonus = doc.bm25_relevance * 0.25;

                let (polarity, confidence, subject) = classify_polarity(&sent, &doc.branch_query);

                candidates.push(CandidateSentence {
                    doc_idx,
                    sentence: sent,
                    tokens,
                    score: metric_bonus + hearst_bonus + doc_bm25_bonus + query_overlap * 0.25,
                    polarity,
                    confidence,
                    subject,
                });
            }
        }

        if candidates.is_empty() {
            return Vec::new();
        }

        // Cap candidate pool for bounded O(N^2) LexRank runtime
        candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
        candidates.truncate(60);

        let n = candidates.len();
        let mut adj = vec![vec![0.0_f32; n]; n];
        let mut row_sums = vec![0.0_f32; n];

        for i in 0..n {
            for j in (i + 1)..n {
                let sim = cosine_similarity(&candidates[i].tokens, &candidates[j].tokens);
                if sim >= 0.10 {
                    adj[i][j] = sim;
                    adj[j][i] = sim;
                    row_sums[i] += sim;
                    row_sums[j] += sim;
                }
            }
        }

        // Power-method LexRank (12 iterations, damping = 0.85)
        let mut lexrank = vec![1.0_f32 / n as f32; n];
        let damping = 0.85_f32;
        for _ in 0..12 {
            let mut next = vec![(1.0 - damping) / n as f32; n];
            for i in 0..n {
                for j in 0..n {
                    if adj[j][i] > 0.0 && row_sums[j] > 0.0 {
                        next[i] += damping * lexrank[j] * (adj[j][i] / row_sums[j]);
                    }
                }
            }
            lexrank = next;
        }

        let max_lr = lexrank.iter().copied().fold(0.0_f32, f32::max).max(1e-6);
        for (i, cand) in candidates.iter_mut().enumerate() {
            cand.score += 0.45 * (lexrank[i] / max_lr);
        }

        // Polarity-stratified MMR selection so Bull, Bear, and NeutralMetric assertions
        // all enter the Equalizer pool without early drowning.
        let mut selected_indices: Vec<usize> = Vec::new();
        let mut used = vec![false; n];
        let lambda = 0.7_f32;

        let target_buckets = [Polarity::Bull, Polarity::Bear, Polarity::NeutralMetric];
        let mut bucket_cursor = 0usize;

        while selected_indices.len() < max_claims && selected_indices.len() < n {
            let desired_polarity = target_buckets[bucket_cursor % target_buckets.len()];
            bucket_cursor += 1;

            let pick = select_mmr_candidate(
                &candidates,
                &used,
                &selected_indices,
                Some(desired_polarity),
                lambda,
            )
            .or_else(|| {
                select_mmr_candidate(&candidates, &used, &selected_indices, None, lambda)
            });

            if let Some(idx) = pick {
                used[idx] = true;
                selected_indices.push(idx);
            } else {
                break;
            }
        }

        selected_indices
            .into_iter()
            .map(|idx| {
                let cand = &candidates[idx];
                let doc = &docs[cand.doc_idx];
                AtomicClaim {
                    id: Uuid::new_v4(),
                    source_url: doc.url.clone(),
                    dom_sha256: doc.dom_sha256.clone(),
                    subject: cand.subject.clone(),
                    statement: cand.sentence.clone(),
                    polarity: cand.polarity,
                    confidence: cand.confidence,
                    cluster_id: None,
                    is_selected: true,
                }
            })
            .collect()
    }

    /// Optional local Micro-SLM extraction (via Ollama) using environment config,
    /// automatically falling back to `extract_algorithmic` if unavailable or invalid.
    pub async fn extract_via_slm(docs: &[ScrapedDocument], max_claims: usize) -> Vec<AtomicClaim> {
        let client = OllamaClient::from_env();
        Self::extract_via_slm_with_client(docs, max_claims, &client).await
    }

    /// Ollama-backed claim extraction parameterized by explicit endpoint and optional model override.
    pub async fn extract_via_slm_with_config(
        docs: &[ScrapedDocument],
        max_claims: usize,
        ollama_url: &str,
        model_override: Option<&str>,
    ) -> Vec<AtomicClaim> {
        let client = OllamaClient::new(ollama_url, model_override.map(ToString::to_string));
        Self::extract_via_slm_with_client(docs, max_claims, &client).await
    }

    /// Ollama-backed claim extraction using a shared `OllamaClient` (reusing HTTP pool and GPU semaphore).
    pub async fn extract_via_slm_with_client(
        docs: &[ScrapedDocument],
        max_claims: usize,
        client: &OllamaClient,
    ) -> Vec<AtomicClaim> {
        if docs.is_empty() || max_claims == 0 {
            return Vec::new();
        }
        if !client.is_configured() {
            return Self::extract_algorithmic(docs, max_claims);
        }

        let focus_query = docs
            .first()
            .map(|d| d.branch_query.trim())
            .filter(|q| !q.is_empty())
            .unwrap_or("the research topic");

        let mut context_blocks = Vec::new();
        for (idx, doc) in docs.iter().take(4).enumerate() {
            let excerpt = build_salient_excerpt(&doc.clean_text, &doc.branch_query, 1800);
            context_blocks.push(format!("[SOURCE {idx}] ({})\n{}", doc.url, excerpt));
        }

        let prompt = format!(
            "Extract up to {max_claims} atomic, verifiable factual claims relevant to: \"{focus_query}\".\n\
             Each `statement` must be one concise factual sentence (<30 words) directly grounded in the sources.\n\
             Return ONLY valid JSON matching: {{\"claims\": [{{\"subject\": string, \"statement\": string, \"polarity\": \"Bull\"|\"Bear\"|\"NeutralMetric\", \"source_index\": integer, \"confidence\": number}}]}}.\n\
             Balance affirmative/benefit (Bull), risk/limitation/cost (Bear), and numeric benchmark (NeutralMetric) claims.\n\n{}",
            context_blocks.join("\n\n")
        );

        let output = match client
            .generate_json(&prompt, 0.0, 1536, "ClaimExtractor")
            .await
        {
            Ok(out) => out,
            Err(reason) => {
                warn!(%reason, "Ollama claim extraction failed; falling back to algorithmic extractor");
                return Self::extract_algorithmic(docs, max_claims);
            }
        };

        let Some(items) = output.value.get("claims").and_then(|v| v.as_array()) else {
            warn!(model = %output.model, "Ollama claim extraction missing `claims` array; falling back");
            return Self::extract_algorithmic(docs, max_claims);
        };

        let parsed: Vec<AtomicClaim> = items
            .iter()
            .filter_map(|item| {
                let statement = json_str(item, "statement");
                if statement.is_empty() {
                    return None;
                }
                let raw_subject = json_str(item, "subject");
                let raw_polarity = json_str(item, "polarity");
                let source_index = json_usize(item, "source_index", 0);
                let confidence = json_f32(item, "confidence", 0.85);
                let doc = docs.get(source_index).or_else(|| docs.first())?;
                Some(AtomicClaim {
                    id: Uuid::new_v4(),
                    source_url: doc.url.clone(),
                    dom_sha256: doc.dom_sha256.clone(),
                    subject: if raw_subject.is_empty() {
                        doc.branch_query.clone()
                    } else {
                        raw_subject
                    },
                    statement,
                    polarity: parse_slm_polarity(&raw_polarity),
                    confidence: if confidence.is_finite() {
                        confidence.clamp(0.1, 1.0)
                    } else {
                        0.85
                    },
                    cluster_id: None,
                    is_selected: true,
                })
            })
            .take(max_claims)
            .collect();

        if parsed.is_empty() {
            warn!(model = %output.model, "Ollama claim extraction produced 0 valid claims; falling back");
            Self::extract_algorithmic(docs, max_claims)
        } else {
            info!(
                model = %output.model,
                claims = parsed.len(),
                elapsed_ms = output.elapsed_ms,
                "Ollama ClaimExtractor extracted atomic claims"
            );
            parsed
        }
    }
}

fn parse_slm_polarity(raw: &str) -> Polarity {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.starts_with("bull")
        || lower.starts_with("positive")
        || lower.starts_with("affirm")
        || lower == "pro"
    {
        Polarity::Bull
    } else if lower.starts_with("bear")
        || lower.starts_with("negative")
        || lower.starts_with("risk")
        || lower.starts_with("crit")
        || lower == "con"
    {
        Polarity::Bear
    } else {
        Polarity::NeutralMetric
    }
}

/// Builds a compact excerpt mixing the document lead and the highest-signal sentences
/// (empirical metrics, contrast cues, and query relevance) so long pages don't lose deep facts.
fn build_salient_excerpt(clean_text: &str, query: &str, max_chars: usize) -> String {
    if clean_text.chars().count() <= max_chars {
        return clean_text.to_string();
    }

    let lead_budget = (max_chars * 4) / 10;
    let lead: String = clean_text.chars().take(lead_budget).collect();
    let remaining_budget = max_chars.saturating_sub(lead.chars().count() + 6);
    if remaining_budget < 120 {
        return lead;
    }

    let query_tokens: HashSet<String> = tokenize_content(query).into_iter().collect();
    let mut ranked: Vec<(usize, f32, String)> = split_sentences(clean_text)
        .into_iter()
        .enumerate()
        .filter(|(_, s)| !lead.contains(s.as_str()))
        .map(|(idx, s)| {
            let tokens = tokenize_content(&s);
            let overlap = if query_tokens.is_empty() {
                0.0
            } else {
                tokens
                    .iter()
                    .filter(|t| query_tokens.contains(t.as_str()))
                    .count() as f32
                    / query_tokens.len() as f32
            };
            let metric = if has_empirical_metric(&s) { 0.45 } else { 0.0 };
            let hearst = if has_hearst_predicate(&s) { 0.2 } else { 0.0 };
            let lower = s.to_ascii_lowercase();
            let contrast = if lower.contains("however")
                || lower.contains("despite")
                || lower.contains("challenge")
                || lower.contains("cost")
                || lower.contains("risk")
                || lower.contains("limitation")
            {
                0.25
            } else {
                0.0
            };
            (idx, overlap * 0.4 + metric + hearst + contrast, s)
        })
        .collect();

    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut chosen: Vec<(usize, String)> = Vec::new();
    let mut used_chars = 0usize;
    for (idx, _, sent) in ranked {
        let len = sent.chars().count() + 1;
        if used_chars + len > remaining_budget {
            continue;
        }
        used_chars += len;
        chosen.push((idx, sent));
    }
    chosen.sort_by_key(|(idx, _)| *idx);

    if chosen.is_empty() {
        clean_text.chars().take(max_chars).collect()
    } else {
        let tail = chosen
            .into_iter()
            .map(|(_, s)| s)
            .collect::<Vec<_>>()
            .join(" ");
        format!("{lead}\n...\n{tail}")
    }
}

fn select_mmr_candidate(
    candidates: &[CandidateSentence],
    used: &[bool],
    selected: &[usize],
    polarity_filter: Option<Polarity>,
    lambda: f32,
) -> Option<usize> {
    let mut best_idx = None;
    let mut best_mmr = f32::NEG_INFINITY;

    for (i, cand) in candidates.iter().enumerate() {
        if used[i] {
            continue;
        }
        if let Some(target_pol) = polarity_filter {
            if cand.polarity != target_pol {
                continue;
            }
        }

        let max_sim = selected
            .iter()
            .map(|&s_idx| cosine_similarity(&cand.tokens, &candidates[s_idx].tokens))
            .fold(0.0_f32, f32::max);

        let mmr = lambda * cand.score - (1.0 - lambda) * max_sim;
        if mmr > best_mmr {
            best_mmr = mmr;
            best_idx = Some(i);
        }
    }

    best_idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use ddr_crawler::metrics::compute_minhash;
    use ddr_protocol::FacetSlot;

    #[test]
    fn extracts_balanced_bull_bear_and_metric_claims() {
        let doc = ScrapedDocument {
            doc_id: Uuid::new_v4(),
            node_id: Uuid::new_v4(),
            url: "https://example.edu/solid-state".into(),
            root_domain: "example.edu".into(),
            branch_query: "solid state batteries".into(),
            facet_slot: FacetSlot::Quantitative,
            hop_depth: 0,
            bm25_relevance: 0.85,
            minhash_sig: compute_minhash("solid state batteries", 64),
            dom_sha256: "c".repeat(64),
            clean_text: "Solid state batteries achieved 450 Wh/kg energy density in laboratory benchmarks across 900 cycles. \
                         Sulfide electrolytes deliver superior safety and faster charging compared to conventional liquid cells. \
                         However, lithium dendrite growth and interfacial cracking remain critical manufacturing bottlenecks and cost risks. \
                         Cell manufacturing requires 120 MPa stack pressure at $145 per kWh under current pilot lines."
                .into(),
        };

        let claims = ClaimExtractor::extract_algorithmic(&[doc], 6);
        assert!(claims.len() >= 3);
        assert!(claims.iter().any(|c| c.polarity == Polarity::Bull));
        assert!(claims.iter().any(|c| c.polarity == Polarity::Bear));
        assert!(claims.iter().all(|c| c.dom_sha256 == "c".repeat(64)));
    }

    #[tokio::test]
    async fn slm_extractor_parses_flexible_ollama_json_and_salient_excerpts() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let seen_body = Arc::new(Mutex::new(String::new()));
        let seen_ref = Arc::clone(&seen_body);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                loop {
                    let Ok(n) = stream.read(&mut chunk).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    let req_str = String::from_utf8_lossy(&raw);
                    if let Some(hdr_end) = req_str.find("\r\n\r\n") {
                        if expected_total.is_none() {
                            let cl = req_str[..hdr_end]
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected_total = Some(hdr_end + 4 + cl);
                        }
                        if raw.len() >= expected_total.unwrap_or(0) {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                let resp_body = if req.starts_with("GET /api/tags") {
                    serde_json::json!({
                        "models": [
                            { "name": "qwen2.5-coder:14b" },
                            { "name": "qwen3:14b" }
                        ]
                    })
                    .to_string()
                } else {
                    if let Some((_, body)) = req.split_once("\r\n\r\n") {
                        *seen_ref.lock().unwrap() = body.to_string();
                    }
                    let inner = serde_json::json!({
                        "claims": [
                            {
                                "subject": "Sulfide Electrolyte",
                                "statement": "Sulfide electrolytes reach 12 mS/cm conductivity at room temperature.",
                                "polarity": "NeutralMetric",
                                "source_index": "0",
                                "confidence": "0.93"
                            },
                            {
                                "subject": "Dendrite Risk",
                                "statement": "Lithium dendrites penetrate grain boundaries at high current density.",
                                "polarity": "Bearish",
                                "source_index": 0,
                                "confidence": 0.91
                            }
                        ]
                    });
                    serde_json::json!({
                        "response": inner.to_string(),
                        "done_reason": "stop"
                    })
                    .to_string()
                };
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            }
        });

        let padding = "Historical background details on early nineteenth century experiments without quantitative data. ".repeat(14);
        let deep_fact = "Measured ionic conductivity reached 12 mS/cm across 900 cycles, however dendrite growth causes short circuits.";
        let doc = ScrapedDocument {
            doc_id: Uuid::new_v4(),
            node_id: Uuid::new_v4(),
            url: "https://example.edu/ssb".into(),
            root_domain: "example.edu".into(),
            branch_query: "solid state batteries".into(),
            facet_slot: FacetSlot::Mechanistic,
            hop_depth: 0,
            bm25_relevance: 0.9,
            minhash_sig: compute_minhash("solid state batteries", 64),
            dom_sha256: "e".repeat(64),
            clean_text: format!(
                "Solid-state batteries replace liquid electrolytes with solid ion conductors. {padding} {deep_fact}"
            ),
        };

        let client = OllamaClient::new(format!("http://{addr}"), None);
        let claims = ClaimExtractor::extract_via_slm_with_client(&[doc], 6, &client).await;

        assert_eq!(claims.len(), 2);
        assert_eq!(claims[0].subject, "Sulfide Electrolyte");
        assert_eq!(claims[0].polarity, Polarity::NeutralMetric);
        assert!((claims[0].confidence - 0.93).abs() < 0.01);
        assert_eq!(claims[1].polarity, Polarity::Bear);

        let body_json: serde_json::Value =
            serde_json::from_str(&seen_body.lock().unwrap()).expect("valid request body");
        assert_eq!(body_json["model"], "qwen3:14b");
        assert_eq!(body_json["think"], false);
        assert_eq!(body_json["keep_alive"], "10m");
        assert!(body_json["prompt"]
            .as_str()
            .unwrap()
            .contains("12 mS/cm across 900 cycles"));

        server.abort();
    }
}
