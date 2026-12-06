//! TEMPORARY live-probe (not part of the standard gate): runs ONE real
//! decompose call against the configured endpoint to expose the fallback
//! reason. Requires LIVE_PROBE_KEY + LIVE_PROBE_MODEL env; skipped otherwise.
use llm_gateway::MachineLlmClient;

#[tokio::test]
async fn live_decompose_probe() {
    let Ok(key) = std::env::var("LIVE_PROBE_KEY") else {
        return; // not set: skip silently
    };
    let endpoint = std::env::var("LIVE_PROBE_URL")
        .unwrap_or_else(|_| "https://api.together.xyz/v1/chat/completions".to_owned());
    let model =
        std::env::var("LIVE_PROBE_MODEL").unwrap_or_else(|_| "zai-org/GLM-5.3-Flash".to_owned());
    let client = MachineLlmClient::new(key, endpoint);
    let outcome = orchestrator::decompose_brief(
        &client,
        "probe-run",
        "Build a Netscape-era 1996 homepage in 5 different color schemes.",
        &model,
    )
    .await;
    println!("CASES: {}", outcome.cases.len());
    for line in &outcome.log {
        println!("LOG: {line}");
    }
    assert!(
        !outcome.log.is_empty() || outcome.cases.len() > 1,
        "probe ran"
    );
}
