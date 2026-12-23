//! A native decision model end to end. Needs a decision GGUF, so it runs
//! only when `RCN_TEST_DECISION_GGUF` names one (e.g. Julia-1, a laya
//! model): `RCN_TEST_DECISION_GGUF=~/models/Julia-1-BF16.gguf cargo
//! test -p rocinante-llama --test decision_model -- --nocapture`.

use std::path::PathBuf;

use rocinante_llama::{DecideError, LlamaSettings, decide};
use serde_json::{Value, json};

fn model() -> Option<PathBuf> {
    std::env::var_os("RCN_TEST_DECISION_GGUF").map(PathBuf::from)
}

// llama.cpp's own System One test (tools/server/tests/unit/test_systemone.py).
fn request() -> Value {
    json!({
        "state": "I was charged twice for my order last week and nobody has replied.",
        "questions": {
            "route": {
                "type": "choice",
                "instructions": "Which team should handle this?",
                "criteria": {"billing": "payments and refunds", "shipping": null, "technical": null}
            },
            "urgency": {
                "type": "score",
                "instructions": "How urgent is this?",
                "criteria": ["can wait", "this week", "today", "right now"]
            },
            "angry": {"type": "noul", "instructions": "Is the customer angry?"}
        }
    })
}

#[tokio::test]
async fn a_decision_model_answers_every_type_in_one_request() {
    let Some(path) = model() else {
        eprintln!("skipped: set RCN_TEST_DECISION_GGUF to a decision GGUF");
        return;
    };
    let d = decide(&path, &LlamaSettings::default(), &request().to_string())
        .await
        .expect("decision");
    eprintln!(
        "{} {}",
        d.family,
        serde_json::to_string_pretty(&d.response).unwrap()
    );
    let answers = &d.response["answers"];
    let mut keys: Vec<&String> = answers.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["angry", "route", "urgency"]);

    let route = &answers["route"];
    let probs = route["probabilities"].as_object().unwrap();
    let mut options: Vec<&String> = probs.keys().collect();
    options.sort();
    assert_eq!(options, ["billing", "shipping", "technical"]);
    let sum: f64 = probs.values().map(|p| p.as_f64().unwrap()).sum();
    assert!((sum - 1.0).abs() < 1e-4, "{sum}");
    let best = probs
        .iter()
        .max_by(|a, b| a.1.as_f64().partial_cmp(&b.1.as_f64()).unwrap())
        .unwrap()
        .0;
    assert_eq!(route["choice"], json!(best));
    let conf = route["confidence"].as_f64().unwrap();
    assert!((0.0..=1.0).contains(&conf));

    let urgency = &answers["urgency"];
    assert_eq!(
        urgency["legend"],
        json!({"0": "can wait", "1": "this week", "2": "today", "3": "right now"})
    );
    let expected: f64 = (0..4)
        .map(|i| i as f64 * urgency["probabilities"][i.to_string()].as_f64().unwrap())
        .sum();
    assert!((urgency["score"].as_f64().unwrap() - expected).abs() < 1e-4);

    let angry = answers["angry"]["noul"].as_f64().unwrap();
    assert!((0.0..=1.0).contains(&angry));
    assert!(d.response["usage"]["input_tokens"].as_i64().unwrap() > 0);
    assert_eq!(d.response["usage"]["output_tokens"], json!(0));

    // The same request again answers the same (the cached context is reused).
    let again = decide(&path, &LlamaSettings::default(), &request().to_string())
        .await
        .expect("decision");
    let p1 = route["probabilities"]["billing"].as_f64().unwrap();
    let p2 = again.response["answers"]["route"]["probabilities"]["billing"]
        .as_f64()
        .unwrap();
    assert!((p1 - p2).abs() < 1e-3, "{p1} vs {p2}");
    release();
}

#[tokio::test]
async fn a_bad_request_says_what_is_wrong() {
    let Some(path) = model() else {
        return;
    };
    let bad = json!({"state": "x", "questions": {"q": {"type": "score", "instructions": "x", "criteria": ["only one"]}}});
    match decide(&path, &LlamaSettings::default(), &bad.to_string()).await {
        Err(DecideError::BadRequest(m)) => assert!(m.contains("2 to 10 levels"), "{m}"),
        other => panic!("{other:?}"),
    }
    release();
}

#[tokio::test]
async fn a_chat_model_is_not_a_decision_model() {
    let Some(dir) = model().and_then(|p| p.parent().map(|d| d.to_path_buf())) else {
        return;
    };
    let Some(chat) = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.to_string_lossy().to_lowercase().contains("qwen")
                && p.extension().is_some_and(|e| e == "gguf")
        })
    else {
        return;
    };
    assert!(rocinante_llama::is_decision_model(&model().unwrap()));
    assert!(!rocinante_llama::is_decision_model(&chat));
    match decide(&chat, &LlamaSettings::default(), &request().to_string()).await {
        Err(DecideError::Failed(m)) => assert!(m.contains("not a decision model"), "{m}"),
        other => panic!("{other:?}"),
    }
    release();
}

/// Metal aborts at exit while a model is still on the GPU.
fn release() {
    assert!(rocinante_llama::release(std::time::Duration::from_secs(10)));
}
