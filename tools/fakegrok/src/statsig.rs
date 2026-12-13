//! `AnalyticsService/BootstrapStatsig`: the feature gates of the desktop app.
//!
//! The desktop (1.9.0) calls this one RPC with the Connect **JSON** codec (`application/json`,
//! a `fetch` with `JSON.stringify`), not protobuf, and takes its feature gates from the answer:
//! without `sand_voice_call` there is no voice-chat button (ground truth §1, §6 F8). A station
//! never calls it; the handler exists so that the real desktop can be pointed at the emulator.
//! The answer is a Statsig bootstrap document with `hash_used: "none"` (gate names in clear).

use http::Response;
use serde_json::{json, Value};

use crate::http::{json_response, Body, Ctx};

/// Connect URL path of the RPC (there is no protobuf type for it in `grokpb`).
pub const BOOTSTRAP_STATSIG: &str = "/aiserver.v1.AnalyticsService/BootstrapStatsig";

/// The bootstrap document for these gates (all on).
pub fn bootstrap_config(gates: &[String], user_id: &str, now_ms: i64) -> Value {
    let feature_gates: serde_json::Map<String, Value> = gates
        .iter()
        .map(|g| (g.clone(), json!({"name": g, "value": true, "rule_id": "fakegrok", "id_type": "userID", "secondary_exposures": []})))
        .collect();
    json!({
        "feature_gates": feature_gates, "dynamic_configs": {}, "layer_configs": {}, "sdkParams": {},
        "has_updates": true, "generator": "fakegrok", "time": now_ms,
        "evaluated_keys": {"userID": user_id}, "hash_used": "none", "user": {"userID": user_id},
    })
}

pub fn bootstrap(ctx: &Ctx) -> Response<Body> {
    let cfg = ctx.inner.cfg();
    let now = ctx.inner.now_ms();
    let config = bootstrap_config(&cfg.statsig_gates, &cfg.auth_id, now);
    // proto3 JSON: the config travels as a string, int64 as a decimal string.
    json_response(200, &json!({"config": config.to_string(), "generatedAtMs": now.to_string()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gates_are_listed_in_clear_and_on() {
        let doc = bootstrap_config(&["sand_voice_call".to_owned()], "user_1", 5);
        assert_eq!(doc["feature_gates"]["sand_voice_call"]["value"], true);
        assert_eq!(doc["feature_gates"]["sand_voice_call"]["name"], "sand_voice_call");
        assert_eq!((doc["hash_used"].as_str(), doc["time"].as_i64()), (Some("none"), Some(5)));
        assert_eq!(doc["user"]["userID"], "user_1");
    }
}
