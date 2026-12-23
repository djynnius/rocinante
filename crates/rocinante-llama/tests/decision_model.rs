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

const STATE: &str = "Order 5521. I was charged twice for the same order, on December 1st and 3rd, \
    $249.99 each. Tracking has not moved since the package left the Memphis hub on the 5th. I \
    emailed support three times and got only automated replies. It is a gift for my daughter's \
    birthday on the 20th. I want the duplicate charge refunded, or I will dispute it with my bank.";

/// 16 questions of every type, as ordered JSON text (option order changes
/// a decision model's answers, and serde_json would sort the keys).
fn questions() -> Vec<(String, String)> {
    let choice = |i: &str, opts: &[&str]| {
        let c: Vec<String> = opts.iter().map(|o| format!("{}:null", json!(o))).collect();
        format!(
            r#"{{"type":"choice","instructions":{},"criteria":{{{}}}}}"#,
            json!(i),
            c.join(",")
        )
    };
    let score = |i: &str, levels: &[&str]| {
        format!(
            r#"{{"type":"score","instructions":{},"criteria":{}}}"#,
            json!(i),
            json!(levels)
        )
    };
    let noul = |i: &str| format!(r#"{{"type":"noul","instructions":{}}}"#, json!(i));
    let all = [
        choice(
            "Which team should handle this?",
            &["billing", "shipping", "technical", "retention"],
        ),
        noul("Is the customer asking for a refund?"),
        noul("Is the customer angry?"),
        score(
            "How urgent is this?",
            &["can wait", "this week", "today", "right now"],
        ),
        noul("Does the customer mention a deadline?"),
        noul("Is the customer threatening a bank dispute?"),
        choice(
            "What is the main problem?",
            &["duplicate charge", "late delivery", "broken item"],
        ),
        score(
            "How likely is the customer to leave?",
            &["unlikely", "maybe", "likely"],
        ),
        noul("Has the customer already contacted support?"),
        noul("Is the item a gift?"),
        choice(
            "Which reply tone fits best?",
            &["apologetic", "neutral", "firm"],
        ),
        noul("Does the customer want the package tracked?"),
        score(
            "How long has the customer been waiting?",
            &["hours", "days", "weeks", "months"],
        ),
        noul("Is this a new customer?"),
        noul("Should a manager see this ticket?"),
        choice(
            "Which hub is mentioned?",
            &["Memphis", "Louisville", "Chicago"],
        ),
    ];
    all.into_iter()
        .enumerate()
        .map(|(i, q)| (format!("q{:02}", i + 1), q))
        .collect()
}

fn body(state: &str, questions: &[(String, String)]) -> String {
    let qs: Vec<String> = questions
        .iter()
        .map(|(id, q)| format!("{}:{q}", json!(id)))
        .collect();
    format!(
        r#"{{"state":{},"questions":{{{}}}}}"#,
        json!(state),
        qs.join(",")
    )
}

/// The odds of an answer: P(true), or the probability of each option.
fn odds(answer: &Value) -> Vec<f64> {
    match answer["probabilities"].as_object() {
        Some(p) => p.values().map(|v| v.as_f64().unwrap()).collect(),
        None => vec![answer["noul"].as_f64().unwrap()],
    }
}

/// A payload holds 1 to 16 questions (`[decisions] batch_size` is the most,
/// not the usual), and a question's answer must not depend on how many
/// share its payload: the prompts share the state's evaluation, and are
/// evaluated together, so every size is asked and checked against the
/// question asked alone. Each request follows one about another state, so
/// none finds its state already evaluated.
#[tokio::test]
async fn every_payload_size_answers_each_question_as_if_asked_alone() {
    let Some(path) = model() else {
        return;
    };
    let s = LlamaSettings::default();
    let all = questions();
    let other = body("A different ticket.", &all[..1]);
    let first = decide(&path, &s, &other).await.expect("decision");
    if matches!(first.family.as_str(), "nimble" | "clef") {
        // these see every question of a payload in each prompt
        release();
        return;
    }
    let mut alone = Vec::new();
    for q in &all {
        decide(&path, &s, &other).await.expect("decision");
        let d = decide(&path, &s, &body(STATE, std::slice::from_ref(q)))
            .await
            .expect("decision");
        alone.push(odds(&d.response["answers"][&q.0]));
    }
    let mut worst = 0.0f64;
    for n in 1..=all.len() {
        decide(&path, &s, &other).await.expect("decision");
        let t = std::time::Instant::now();
        let d = decide(&path, &s, &body(STATE, &all[..n]))
            .await
            .expect("decision");
        let answers = d.response["answers"].as_object().unwrap();
        assert_eq!(answers.len(), n, "{n} questions");
        for (i, (id, _)) in all[..n].iter().enumerate() {
            for (a, b) in odds(&answers[id]).iter().zip(&alone[i]) {
                worst = worst.max((a - b).abs());
                assert!(
                    (a - b).abs() < 2e-3,
                    "{n} questions, {id}: {a} vs {b} alone"
                );
            }
        }
        eprintln!("{n:>2} questions: {:.2}s", t.elapsed().as_secs_f64());
    }
    eprintln!("largest difference from a question asked alone: {worst:.1e}");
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
