//! WASM parity runner for the cross-binding policy fixture.
//!
//! §7 of the 0.7.0-beta.1 plan. Runs under `wasm-bindgen-test` and
//! exercises `WasmPolicyStore` against the shared scenario at
//! `spec/policy_parity_fixture.json`. The fixture content is embedded
//! at compile time via `include_str!` so it's reachable from the
//! browser/Node runtime (no filesystem access required).

#![cfg(target_arch = "wasm32")]

use std::sync::Arc;

use agentstategraph::Repository;
use agentstategraph_storage::IndexedDbStorage;
use agentstategraph_wasm::WasmPolicyStore;
use serde_json::Value;
use wasm_bindgen_test::*;

// wasm_bindgen_test_configure!(run_in_browser); // drop to allow --node tests

const FIXTURE: &str = include_str!("../../../spec/policy_parity_fixture.json");

fn new_store(prefix: &str, agent_id: &str) -> WasmPolicyStore {
    // The binding's own storage: in memory until the JS bridge drains it,
    // so no browser is needed.
    let repo = Repository::new(Box::new(IndexedDbStorage::new("policy-parity")));
    repo.init().expect("init");
    repo.set_json(
        "main",
        "/_bootstrap",
        &serde_json::json!({"ok": true}),
        agentstategraph::CommitOptions::new(
            "parity",
            agentstategraph_core::IntentCategory::Checkpoint,
            "bootstrap",
        ),
    )
    .expect("bootstrap commit");
    WasmPolicyStore::from_repo(Arc::new(repo), prefix, agent_id)
}

#[wasm_bindgen_test]
fn parity_fixture_matches_through_wasm() {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture json");
    let prefix = fixture["prefix"].as_str().unwrap_or("/policies");
    let agent_id = fixture["agent_id"].as_str().unwrap_or("parity-runner");
    let ref_name = fixture["ref"].as_str().unwrap_or("main");

    let ps = new_store(prefix, agent_id);

    for pol in fixture["policies"].as_array().unwrap() {
        ps.propose(ref_name, &pol.to_string())
            .unwrap_or_else(|e| panic!("propose {}: {e:?}", pol["path"]));
    }
    for r in fixture["ratify"].as_array().unwrap() {
        ps.ratify(
            ref_name,
            r["path"].as_str().unwrap(),
            r["ratifier"].as_str().unwrap(),
            r["reasoning"].as_str().unwrap(),
        )
        .unwrap_or_else(|e| panic!("ratify {}: {e:?}", r["path"]));
    }

    for entry in fixture["change_proposals"].as_array().unwrap() {
        let label = entry["label"].as_str().unwrap_or("<unlabelled>");
        let expected_kind = entry["expected_decision_kind"].as_str().unwrap();
        let out = ps
            .evaluate_change(ref_name, &entry["proposal"].to_string(), None)
            .unwrap_or_else(|e| panic!("evaluate_change {label}: {e:?}"));
        let d: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            d["kind"].as_str().unwrap_or(""),
            expected_kind,
            "{label}: decision.kind mismatch (got {out})"
        );
        if let Some(prefix_expected) = entry
            .get("expected_matched_policy_prefix")
            .and_then(|v| v.as_str())
        {
            let matched = d["matched_policy"].as_str().unwrap_or("");
            assert!(
                matched.starts_with(prefix_expected),
                "{label}: matched_policy {matched:?} should start with {prefix_expected:?}"
            );
        }
    }

    for entry in fixture["evaluate"].as_array().unwrap() {
        let label = entry["label"].as_str().unwrap_or("<unlabelled>");
        let expected_kind = entry["expected_decision_kind"].as_str().unwrap();
        let out = ps
            .evaluate(
                ref_name,
                &entry["situation"].to_string(),
                entry["action"].as_str().unwrap(),
                entry["agent_id"].as_str().unwrap(),
                None,
            )
            .unwrap_or_else(|e| panic!("evaluate {label}: {e:?}"));
        let d: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            d["kind"].as_str().unwrap_or(""),
            expected_kind,
            "{label}: decision.kind mismatch (got {out})"
        );
    }

    // 5. (0.7.5 §6) Optional extra_policies + ratify_extra + tenant/external
    //    evaluate blocks. Runners that pre-date 0.7.5 can ignore these keys.
    if let Some(extras) = fixture.get("extra_policies").and_then(|v| v.as_array()) {
        for pol in extras {
            ps.propose(ref_name, &pol.to_string())
                .unwrap_or_else(|e| panic!("propose extra {}: {e:?}", pol["path"]));
        }
    }
    if let Some(rats) = fixture.get("ratify_extra").and_then(|v| v.as_array()) {
        for r in rats {
            ps.ratify(
                ref_name,
                r["path"].as_str().unwrap(),
                r["ratifier"].as_str().unwrap(),
                r["reasoning"].as_str().unwrap(),
            )
            .unwrap_or_else(|e| panic!("ratify extra {}: {e:?}", r["path"]));
        }
    }

    if let Some(tenants) = fixture.get("tenant_evaluate").and_then(|v| v.as_array()) {
        for entry in tenants {
            let label = entry["label"].as_str().unwrap_or("<unlabelled>");
            let expected_kind = entry["expected_decision_kind"].as_str().unwrap();
            let tenant = entry
                .get("tenant_filter")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let out = ps
                .evaluate(
                    ref_name,
                    &entry["situation"].to_string(),
                    entry["action"].as_str().unwrap(),
                    entry["agent_id"].as_str().unwrap(),
                    tenant,
                )
                .unwrap_or_else(|e| panic!("tenant evaluate {label}: {e:?}"));
            let d: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(
                d["kind"].as_str().unwrap_or(""),
                expected_kind,
                "tenant {label}: decision.kind mismatch (got {out})"
            );
            if let Some(prefix_expected) = entry
                .get("expected_matched_policy_prefix")
                .and_then(|v| v.as_str())
            {
                let matched = d["matched_policy"].as_str().unwrap_or("");
                assert!(
                    matched.starts_with(prefix_expected),
                    "tenant {label}: matched_policy {matched:?} should start with {prefix_expected:?}"
                );
            }
        }
    }

    if let Some(exts) = fixture.get("external_evaluate").and_then(|v| v.as_array()) {
        for entry in exts {
            let label = entry["label"].as_str().unwrap_or("<unlabelled>");
            let expected_kind = entry["expected_decision_kind"].as_str().unwrap();
            // No external runner registered → policy with external_evaluator
            // set is skipped, falling through to no_policy_match.
            let out = ps
                .evaluate(
                    ref_name,
                    &entry["situation"].to_string(),
                    entry["action"].as_str().unwrap(),
                    entry["agent_id"].as_str().unwrap(),
                    None,
                )
                .unwrap_or_else(|e| panic!("external evaluate {label}: {e:?}"));
            let d: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(
                d["kind"].as_str().unwrap_or(""),
                expected_kind,
                "external {label}: decision.kind mismatch (got {out})"
            );
        }
    }
}
