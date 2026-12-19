use axum::{
    extract::Query,
    response::Html,
    routing::{get, post},
    Json, Router,
};
use ddr_engine::{CoordinatorConfig, ResearchCoordinator};
use ddr_protocol::{ClientAction, EngineBroadcast, ExecutionMode, NodeStatus};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Mutex};
use uuid::Uuid;

#[derive(Deserialize)]
struct SearchParams {
    q: String,
}

async fn wait_for_node_complete(
    rx: &mut broadcast::Receiver<EngineBroadcast>,
    target_id: Uuid,
    timeout_secs: u64,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(EngineBroadcast::NodeUpdated {
            node_id,
            status: NodeStatus::Complete,
            ..
        })) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await
        {
            if node_id == target_id {
                return true;
            }
        }
    }
    false
}

#[tokio::test]
async fn engine_respects_max_depth_ceiling_without_proposing_deeper_children() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_for_search = base_url.clone();

    let app = Router::new()
        .route(
            "/autocompleter",
            get(|Query(params): Query<SearchParams>| async move {
                Json(serde_json::json!([format!("{} overview", params.q)]))
            }),
        )
        .route(
            "/search",
            get(move |Query(params): Query<SearchParams>| {
                let base = base_for_search.clone();
                async move {
                    let _ = params.q;
                    Json(serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base}/page-1"),
                                "title": "Battery Chemistry Advances",
                                "content": "Solid electrolytes and thermal stability comparisons."
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/page-1",
            get(|| async {
                Html(
                    r#"<html><head><title>Solid State Ionics</title></head><body><article>
                    <p>Sulfide electrolytes achieve 450 Wh/kg energy density and improve safety across 900 cycles in solid state battery prototypes.</p>
                    <p>However, lithium dendrite penetration and ceramic sintering costs remain major barriers for commercial scale-up.</p>
                    </article></body></html>"#
                        .to_string(),
                )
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
            topic: "solid state batteries".into(),
            max_depth: 1,
            max_sources: 2,
            mode: ExecutionMode::InteractiveSteered,
        })
        .await;

    let mut root_id = None;
    let mut depth1_child = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
            match ev {
                EngineBroadcast::NodeAdded { node } if node.depth == 0 => root_id = Some(node.id),
                EngineBroadcast::NodeAdded { node }
                    if node.depth == 1 && depth1_child.is_none() =>
                {
                    depth1_child = Some(node.id);
                }
                _ => {}
            }
            if root_id.is_some() && depth1_child.is_some() {
                break;
            }
        }
    }

    let root_id = root_id.expect("root node added");
    let child_id = depth1_child.expect("depth-1 proposed child added");

    // Ensure root finishes before exploring child
    {
        let mut guard_done = coordinator.graph.read().await.get_node(&root_id).unwrap().status
            == NodeStatus::Complete;
        if !guard_done {
            guard_done = wait_for_node_complete(&mut rx, root_id, 4).await;
        }
        assert!(guard_done, "root must reach Complete");
    }

    coordinator
        .handle_action(ClientAction::Explore { node_id: child_id })
        .await;
    assert!(
        wait_for_node_complete(&mut rx, child_id, 5).await,
        "depth-1 child must complete"
    );

    let graph = coordinator.graph.read().await;
    let child = graph.get_node(&child_id).unwrap();
    assert_eq!(child.depth, 1);
    assert!(
        !child.suggested_branches.is_empty(),
        "leaf node should still record suggested_branches metadata"
    );
    assert!(
        graph.all_nodes().iter().all(|n| n.depth <= 1),
        "max_depth=1 must prevent materializing depth-2 Proposed nodes"
    );

    server.abort();
}

#[tokio::test]
async fn engine_promotes_subthreshold_docs_and_hops_depth1_citations() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_for_search = base_url.clone();
    let base_for_root = base_url.clone();

    let app = Router::new()
        .route(
            "/autocompleter",
            get(|Query(params): Query<SearchParams>| async move {
                Json(serde_json::json!([format!("{} overview", params.q)]))
            }),
        )
        .route(
            "/search",
            get(move || {
                let base = base_for_search.clone();
                async move {
                    Json(serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base}/summary"),
                                "title": "Concise Landing Abstract",
                                "content": "Fusion magnet benchmark summary."
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/summary",
            get(move || {
                let base = base_for_root.clone();
                async move {
                    // ~45 words: above MIN_FALLBACK_WORDS (30) but below min_quality_words (120)
                    Html(format!(
                        r#"<html><head><title>Compact Tokamak Summary</title></head><body><article>
                        <p>High-temperature superconducting magnets enable 20 Tesla magnetic fields inside compact tokamak reactors, reducing plasma volume requirements while introducing quench detection risks during rapid ramp testing.</p>
                        <p>See the <a href="{base}/study.html">primary benchmark study</a> for coil quench metrics and cost figures.</p>
                        </article></body></html>"#
                    ))
                }
            }),
        )
        .route(
            "/study.html",
            get(|| async {
                Html(
                    r#"<html><head><title>Primary Coil Quench Study</title></head><body><article>
                    <p>Laboratory quench testing on REBCO fusion magnets recorded 20.4 Tesla peak field and 14% faster thermal recovery, however tape delamination and cryogenic cooling cost remain key engineering challenges.</p>
                    </article></body></html>"#
                        .to_string(),
                )
            }),
        );

    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let temp_dir = std::env::temp_dir().join(format!("ddr-engine-subthresh-{}", Uuid::new_v4()));
    let (tx, mut rx) = broadcast::channel(64);
    let cfg = CoordinatorConfig {
        search_endpoint: base_url,
        data_dir: Some(temp_dir.clone()),
        use_ollama: false,
        ollama_url: String::new(),
        ollama_model: None,
        max_concurrent_fetches: 2,
        // High quality bar so both ~45-word pages enter subthreshold_docs and get promoted
        min_quality_words: 120,
    };
    let coordinator = ResearchCoordinator::with_config(tx, cfg);

    coordinator
        .handle_action(ClientAction::Start {
            topic: "compact fusion magnets".into(),
            max_depth: 1,
            max_sources: 3,
            mode: ExecutionMode::InteractiveSteered,
        })
        .await;

    let root_id = match rx.recv().await.expect("NodeAdded expected") {
        EngineBroadcast::NodeAdded { node } => node.id,
        other => panic!("unexpected broadcast: {other:?}"),
    };
    assert!(
        wait_for_node_complete(&mut rx, root_id, 5).await,
        "root must complete using promoted subthreshold docs"
    );

    let graph = coordinator.graph.read().await;
    let root = graph.get_node(&root_id).unwrap();
    assert_eq!(root.sources.len(), 2, "must include depth-0 summary + depth-1 citation hop");
    assert!(root.sources.iter().any(|s| s.hop_depth == 0));
    assert!(root.sources.iter().any(|s| s.hop_depth == 1));
    assert!(!root.findings.is_empty(), "promoted docs must yield claims");
    assert!(temp_dir.join("raw").join(format!("{root_id}.txt")).exists());
    assert!(temp_dir.join("nodes").join(format!("{root_id}.json")).exists());

    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    server.abort();
}

#[tokio::test]
async fn engine_prune_cancels_inflight_crawl_and_prevents_late_completion() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_for_search = base_url.clone();

    let app = Router::new()
        .route(
            "/autocompleter",
            get(|Query(params): Query<SearchParams>| async move {
                Json(serde_json::json!([format!("{} overview", params.q)]))
            }),
        )
        .route(
            "/search",
            get(move || {
                let base = base_for_search.clone();
                async move {
                    Json(serde_json::json!({
                        "results": [
                            {
                                "url": format!("{base}/slow-page"),
                                "title": "Slow Page",
                                "content": "Slow crawl target."
                            }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/slow-page",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(600)).await;
                Html("<article><p>Slow response that should be cancelled before completion.</p></article>".to_string())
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
        min_quality_words: 10,
    };
    let coordinator = ResearchCoordinator::with_config(tx, cfg);

    coordinator
        .handle_action(ClientAction::Start {
            topic: "slow research target".into(),
            max_depth: 1,
            max_sources: 2,
            mode: ExecutionMode::InteractiveSteered,
        })
        .await;

    let mut root_id = None;
    let mut reached_scraping = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            match ev {
                EngineBroadcast::NodeAdded { node } => root_id = Some(node.id),
                EngineBroadcast::NodeUpdated {
                    status: NodeStatus::Scraping,
                    ..
                } => {
                    reached_scraping = true;
                    break;
                }
                _ => {}
            }
        }
    }
    let root_id = root_id.expect("root added");
    assert!(reached_scraping, "node should enter Scraping before prune");

    coordinator
        .handle_action(ClientAction::Prune { node_id: root_id })
        .await;

    // Wait longer than the slow-page delay to ensure cancelled task never completes
    tokio::time::sleep(Duration::from_millis(750)).await;

    let mut saw_pruned = false;
    let mut saw_late_complete = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            EngineBroadcast::NodePruned { node_id } if node_id == root_id => saw_pruned = true,
            EngineBroadcast::NodeUpdated {
                node_id,
                status: NodeStatus::Complete,
                ..
            } if node_id == root_id => saw_late_complete = true,
            _ => {}
        }
    }

    assert!(saw_pruned, "Prune must emit NodePruned");
    assert!(!saw_late_complete, "Cancelled crawl must not complete after Prune");
    assert_eq!(
        coordinator.graph.read().await.get_node(&root_id).unwrap().status,
        NodeStatus::Pruned
    );

    server.abort();
}

#[tokio::test]
async fn engine_restart_clears_previous_session_and_resets_cleanly() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_for_search = base_url.clone();

    let app = Router::new()
        .route(
            "/autocompleter",
            get(|Query(params): Query<SearchParams>| async move {
                Json(serde_json::json!([format!("{} overview", params.q)]))
            }),
        )
        .route(
            "/search",
            get(move || {
                let base = base_for_search.clone();
                async move {
                    Json(serde_json::json!({
                        "results": [
                            { "url": format!("{base}/doc"), "title": "Doc", "content": "Topic overview." }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/doc",
            get(|| async {
                Html("<article><p>Hydrogen electrolyzers split water using renewable electricity while iridium catalyst cost and membrane durability limit scale-up.</p></article>".to_string())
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
            topic: "green hydrogen".into(),
            max_depth: 1,
            max_sources: 1,
            mode: ExecutionMode::InteractiveSteered,
        })
        .await;
    let first_root = match rx.recv().await.unwrap() {
        EngineBroadcast::NodeAdded { node } => node.id,
        other => panic!("unexpected event: {other:?}"),
    };
    assert!(wait_for_node_complete(&mut rx, first_root, 4).await);

    // Start a brand-new topic over a non-empty graph: old nodes must be cleared
    coordinator
        .handle_action(ClientAction::Start {
            topic: "perovskite solar".into(),
            max_depth: 2,
            max_sources: 2,
            mode: ExecutionMode::InteractiveSteered,
        })
        .await;

    let mut saw_clear_snapshot = false;
    let mut second_root = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
            match ev {
                EngineBroadcast::GraphSnapshot { nodes, .. } if nodes.is_empty() => {
                    saw_clear_snapshot = true;
                }
                EngineBroadcast::NodeAdded { node } if node.depth == 0 => {
                    second_root = Some(node.id);
                    break;
                }
                _ => {}
            }
        }
    }

    assert!(saw_clear_snapshot, "starting over non-empty session must reset canvas");
    let second_root = second_root.expect("second root node added");
    assert_ne!(first_root, second_root);
    assert!(wait_for_node_complete(&mut rx, second_root, 4).await);
    assert!(coordinator.graph.read().await.get_node(&first_root).is_none());

    // Reset must empty the graph
    coordinator.handle_action(ClientAction::Reset).await;
    assert!(coordinator.graph.read().await.all_nodes().is_empty());

    server.abort();
}

#[tokio::test]
async fn engine_probe_prunes_old_proposed_children_and_forwards_override_to_ollama() {
    let branch_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let branch_prompts_ref = Arc::clone(&branch_prompts);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let base_for_search = base_url.clone();

    let app = Router::new()
        .route(
            "/autocompleter",
            get(|Query(params): Query<SearchParams>| async move {
                Json(serde_json::json!([format!("{} overview", params.q)]))
            }),
        )
        .route(
            "/search",
            get(move || {
                let base = base_for_search.clone();
                async move {
                    Json(serde_json::json!({
                        "results": [
                            { "url": format!("{base}/article"), "title": "Reactor Safety", "content": "SMR licensing and fuel supply." }
                        ]
                    }))
                }
            }),
        )
        .route(
            "/article",
            get(|| async {
                Html(
                    "<article><h2>Passive Cooling Design</h2><p>Small modular reactors use passive convection cooling, however NRC licensing delays and HALEU fuel enrichment supply remain bottlenecks.</p></article>"
                        .to_string(),
                )
            }),
        )
        .route(
            "/api/tags",
            get(|| async {
                Json(serde_json::json!({ "models": [{ "name": "qwen2.5:7b" }] }))
            }),
        )
        .route(
            "/api/generate",
            post(move |Json(payload): Json<serde_json::Value>| {
                let prompts = Arc::clone(&branch_prompts_ref);
                async move {
                    let prompt = payload["prompt"].as_str().unwrap_or("").to_string();
                    if prompt.contains("Extract up to") {
                        return Json(serde_json::json!({
                            "response": serde_json::json!({
                                "claims": [{
                                    "subject": "SMR",
                                    "statement": "SMRs rely on passive convection cooling.",
                                    "polarity": "Bull",
                                    "source_index": 0,
                                    "confidence": 0.9
                                }]
                            }).to_string()
                        }));
                    }

                    prompts.lock().await.push(prompt.clone());
                    let is_probe = prompt.contains("User Probe Focus Override:");
                    let branches = if is_probe {
                        serde_json::json!([
                            {
                                "topic": "NRC Part 53 Licensing Timeline",
                                "query": "SMR NRC Part 53 licensing review duration",
                                "slot": "Comparative",
                                "significance_score": 0.92
                            },
                            {
                                "topic": "HALEU Fuel Supply Bottleneck",
                                "query": "HALEU enrichment capacity small modular reactors",
                                "slot": "Economic",
                                "significance_score": 0.89
                            }
                        ])
                    } else {
                        serde_json::json!([
                            {
                                "topic": "Passive Decay Heat Removal",
                                "query": "SMR passive convection cooling mechanism",
                                "slot": "Mechanistic",
                                "significance_score": 0.88
                            }
                        ])
                    };

                    Json(serde_json::json!({
                        "response": serde_json::json!({ "branches": branches }).to_string()
                    }))
                }
            }),
        );

    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (tx, mut rx) = broadcast::channel(64);
    let cfg = CoordinatorConfig {
        search_endpoint: base_url.clone(),
        data_dir: None,
        use_ollama: true,
        ollama_url: base_url,
        ollama_model: None,
        max_concurrent_fetches: 2,
        min_quality_words: 15,
    };
    let coordinator = ResearchCoordinator::with_config(tx, cfg);

    coordinator
        .handle_action(ClientAction::Start {
            topic: "small modular reactors".into(),
            max_depth: 1,
            max_sources: 2,
            mode: ExecutionMode::InteractiveSteered,
        })
        .await;

    let mut root_id = None;
    let mut initial_children = Vec::new();
    let mut initial_complete = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
            match ev {
                EngineBroadcast::NodeAdded { node } if node.depth == 0 => root_id = Some(node.id),
                EngineBroadcast::NodeAdded { node } if node.depth == 1 => {
                    initial_children.push(node.id);
                }
                EngineBroadcast::NodeUpdated {
                    node_id,
                    status: NodeStatus::Complete,
                    ..
                } if Some(node_id) == root_id => {
                    initial_complete = true;
                }
                _ => {}
            }
            if initial_complete {
                let expected = coordinator
                    .graph
                    .read()
                    .await
                    .get_node(&root_id.unwrap())
                    .map(|n| n.suggested_branches.len())
                    .unwrap_or(0);
                if initial_children.len() >= expected && !initial_children.is_empty() {
                    break;
                }
            }
        }
    }
    let root_id = root_id.expect("root node");
    let old_child_id = *initial_children.first().expect("initial proposed child");

    // Probe the root with a custom query and focus override
    coordinator
        .handle_action(ClientAction::Probe {
            node_id: root_id,
            custom_query: "small modular reactors regulatory bottlenecks".into(),
            prompt_override: Some("regulatory licensing and HALEU fuel".into()),
        })
        .await;

    let mut old_child_pruned = false;
    let mut probed_complete = false;
    let mut refreshed_topics = Vec::new();
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline2 {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await {
            match ev {
                EngineBroadcast::NodePruned { node_id } if node_id == old_child_id => {
                    old_child_pruned = true;
                }
                EngineBroadcast::NodeUpdated {
                    node_id,
                    status: NodeStatus::Complete,
                    node,
                } if node_id == root_id
                    && node.query == "small modular reactors regulatory bottlenecks" =>
                {
                    probed_complete = true;
                }
                EngineBroadcast::NodeAdded { node } if probed_complete && node.depth == 1 => {
                    refreshed_topics.push(node.topic);
                }
                _ => {}
            }
            if old_child_pruned && probed_complete && refreshed_topics.len() >= 2 {
                break;
            }
        }
    }

    assert!(old_child_pruned, "Probe must prune old Proposed children");
    assert!(probed_complete, "Probed root must complete with updated query");
    assert!(refreshed_topics.contains(&"NRC Part 53 Licensing Timeline".to_string()));
    assert!(refreshed_topics.contains(&"HALEU Fuel Supply Bottleneck".to_string()));

    let graph = coordinator.graph.read().await;
    assert_eq!(
        graph.get_node(&old_child_id).map(|n| n.status),
        Some(NodeStatus::Pruned)
    );

    let prompts = branch_prompts.lock().await;
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("User Probe Focus Override: regulatory licensing and HALEU fuel"));

    server.abort();
}
