//! OWNER: RouterCore. TypeSafe System One (`POST /v1/systemone`, docs.typesafe.ai/api/system-one): a
//! state and named typed questions in one JSON request, one typed answer per question back. The bundled
//! Jev rows live here too: omp's catalog has no judge-only models.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail, ensure};
use serde_json::{Map, Value, json};

use super::{cost, http, retry_after, with_cancel};
use crate::judge::{Answer, JudgeRequest, JudgeResult, Question};
use crate::{AuthStore, Model, ModelCost, RequestMetrics, Usage, model_ref};

pub(crate) const API: &str = "typesafe";
const BASE_URL: &str = "https://api.typesafe.ai";
/// 429 (rate limit) and 529 (overloaded) are retried this many times, as the docs ask.
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
/// Hosted Jev answers 400 above 32 questions a request (omp `judgment-questions.kdl`, observed since
/// 2026-10-01; the docs cite only the token budget), so larger requests go in chunks.
const MAX_QUESTIONS: usize = 32;

/// Jev rows (docs.typesafe.ai/models): the `jev-latest` alias and the versioned ids. $42 per billion input
/// tokens; output tokens are free. 64k tokens per request without the long-context header.
pub(crate) fn models() -> Vec<Model> {
    [
        ("jev-latest", "Jev (latest)"),
        ("jev-1.14.0", "Jev 1.14"),
        ("jev-1.13.0", "Jev 1.13"),
    ]
    .into_iter()
    .map(|(id, name)| Model {
        provider: "typesafe".into(),
        id: id.into(),
        name: name.into(),
        api: API.into(),
        base_url: BASE_URL.into(),
        reasoning: false,
        input: vec!["text".into(), "image".into()],
        cost: ModelCost {
            input: 0.042,
            ..Default::default()
        },
        context_window: 65_536,
        max_tokens: 0,
        headers: Default::default(),
        kind: Some("judge".into()),
    })
    .collect()
}

pub(crate) async fn judge(
    auth: &AuthStore,
    model: &Model,
    req: &JudgeRequest,
) -> anyhow::Result<JudgeResult> {
    ensure!(
        model.is_judge() && model.api == API,
        "{} is not a System One model",
        model_ref(model)
    );
    req.validate()?;
    let started = Instant::now();
    let run = async {
        let auth = auth.resolve(model).await?;
        let key = auth
            .bearer
            .or(auth.api_key)
            .ok_or_else(|| anyhow!("no TypeSafe API key; add one for `typesafe` in Settings"))?;
        let url = format!(
            "{}/v1/systemone",
            auth.base_url
                .as_deref()
                .unwrap_or(&model.base_url)
                .trim_end_matches('/')
        );
        let mut out = JudgeResult::default();
        for chunk in req.questions.chunks(MAX_QUESTIONS) {
            let part = JudgeRequest {
                state: req.state.clone(),
                questions: chunk.to_vec(),
                cancel: None,
            };
            let (v, metrics) = send(model, &url, &key, &body(model, &part), &req.cancel).await?;
            let got = decode(&part, &v)?;
            out.answers.extend(got.answers);
            out.usage.input += got.usage.input;
            out.usage.output += got.usage.output;
            out.model = got.model;
            out.metrics.http_status = metrics.http_status;
            out.metrics.retries += metrics.retries;
        }
        anyhow::Ok(out)
    };
    let mut out = with_cancel(&req.cancel, run)
        .await
        .ok_or_else(|| anyhow!("aborted"))??;
    out.usage.cost = cost(model, &out.usage, 0);
    out.metrics.duration_ms = started.elapsed().as_millis() as u64;
    Ok(out)
}

pub(crate) fn body(model: &Model, req: &JudgeRequest) -> Value {
    let questions: Map<String, Value> = req
        .questions
        .iter()
        .map(|(name, q)| {
            let v = match q {
                Question::Choice {
                    instructions,
                    options,
                } => json!({
                    "type": "choice",
                    "instructions": instructions,
                    "criteria": options
                        .iter()
                        .map(|(n, d)| (n.clone(), if d.is_empty() { Value::Null } else { json!(d) }))
                        .collect::<Map<_, _>>(),
                }),
                Question::Score {
                    instructions,
                    levels,
                } => json!({"type": "score", "instructions": instructions, "criteria": levels}),
                Question::Noul {
                    instructions,
                    yes,
                    no,
                } => {
                    let mut v = json!({"type": "noul", "instructions": instructions});
                    if yes.is_some() || no.is_some() {
                        v["criteria"] = json!({"true": yes, "false": no});
                    }
                    v
                }
            };
            (name.clone(), v)
        })
        .collect();
    json!({"model": model.id, "state": req.state, "questions": questions})
}

/// POSTs the request, retrying 429 and 529; returns the JSON body and the transport metrics.
async fn send(
    model: &Model,
    url: &str,
    key: &str,
    body: &Value,
    cancel: &Option<tokio_util::sync::CancellationToken>,
) -> anyhow::Result<(Value, RequestMetrics)> {
    let mut metrics = RequestMetrics::default();
    loop {
        let mut b = http::client()
            .post(url)
            .header("authorization", format!("Bearer {key}"));
        for (k, v) in &model.headers {
            b = b.header(k, v);
        }
        let resp = b
            .json(body)
            .send()
            .await
            .context("TypeSafe request failed")?;
        let status = resp.status();
        metrics.http_status = Some(status.as_u16());
        if status.is_success() {
            let v = resp.json().await.context("TypeSafe response is not JSON")?;
            return Ok((v, metrics));
        }
        let headers = http::header_map(resp.headers());
        let text = resp.text().await.unwrap_or_default();
        let wait = retry_after(&headers);
        let transient = matches!(status.as_u16(), 429 | 529);
        if !transient || metrics.retries >= MAX_RETRIES || wait.is_some_and(|d| d > MAX_RETRY_AFTER)
        {
            bail!(
                "TypeSafe request failed ({status}): {}",
                error_message(&text)
            );
        }
        let delay = wait.unwrap_or(Duration::from_secs(1 << metrics.retries));
        metrics.retries += 1;
        tracing::warn!(model = %model.id, retries = metrics.retries, ?delay, "retrying TypeSafe ({status})");
        if with_cancel(cancel, tokio::time::sleep(delay))
            .await
            .is_none()
        {
            bail!("aborted");
        }
    }
}

/// `detail` of an error body: a string, an object with `message`, or validation errors (`loc` and `msg`
/// only: `input` previews the rejected request, which stays out of logs).
fn error_message(body: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return body.chars().take(300).collect();
    };
    match v.get("detail") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|e| {
                let loc: Vec<String> = (e.get("loc").and_then(Value::as_array))
                    .into_iter()
                    .flatten()
                    .map(|p| p.as_str().map_or_else(|| p.to_string(), str::to_string))
                    .collect();
                let msg = e.get("msg").and_then(Value::as_str).unwrap_or("invalid");
                format!("{}: {msg}", loc.join("."))
            })
            .collect::<Vec<_>>()
            .join("; "),
        Some(d) => d
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| d.to_string(), str::to_string),
        None => body.chars().take(300).collect(),
    }
}

/// Reads one answer per question of `req`; a missing answer or one of the wrong type is an error.
pub(crate) fn decode(req: &JudgeRequest, v: &Value) -> anyhow::Result<JudgeResult> {
    let answers = v
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("TypeSafe response has no `answers`"))?;
    let mut out = BTreeMap::new();
    for (name, q) in &req.questions {
        let a = answers
            .get(name)
            .ok_or_else(|| anyhow!("TypeSafe gave no answer for `{name}`"))?;
        let got = a.get("type").and_then(Value::as_str).unwrap_or("");
        ensure!(
            got == q.kind(),
            "TypeSafe answered `{name}` as `{got}`, asked `{}`",
            q.kind()
        );
        let num = |k: &str| a.get(k).and_then(Value::as_f64);
        let probs = || -> BTreeMap<String, f64> {
            (a.get("probabilities").and_then(Value::as_object))
                .into_iter()
                .flatten()
                .filter_map(|(k, p)| Some((k.clone(), p.as_f64()?)))
                .collect()
        };
        let answer = match q {
            Question::Choice { options, .. } => {
                let choice = a
                    .get("choice")
                    .and_then(Value::as_str)
                    .filter(|c| options.iter().any(|(n, _)| n == c))
                    .ok_or_else(|| anyhow!("TypeSafe chose no listed option for `{name}`"))?;
                Answer::Choice {
                    choice: choice.to_string(),
                    probabilities: Some(probs()),
                    confidence: num("confidence"),
                }
            }
            Question::Score { levels, .. } => {
                let p = probs();
                Answer::Score {
                    score: num("score").ok_or_else(|| anyhow!("no score for `{name}`"))?,
                    probabilities: Some(
                        (0..levels.len())
                            .map(|i| p.get(&i.to_string()).copied().unwrap_or(0.0))
                            .collect(),
                    ),
                    confidence: num("confidence"),
                }
            }
            Question::Noul { .. } => {
                let p = num("noul").ok_or_else(|| anyhow!("no probability for `{name}`"))?;
                Answer::Noul {
                    yes: p >= 0.5,
                    probability: Some(p),
                }
            }
        };
        out.insert(name.clone(), answer);
    }
    let tokens = |k: &str| v.pointer(&format!("/usage/{k}")).and_then(Value::as_u64);
    Ok(JudgeResult {
        answers: out,
        usage: Usage {
            input: tokens("input_tokens").unwrap_or(0),
            output: tokens("output_tokens").unwrap_or(0),
            ..Default::default()
        },
        model: v.get("model").and_then(Value::as_str).map(str::to_string),
        metrics: RequestMetrics::default(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::auth::testutil::{json_handler, serve};

    fn jev(base_url: &str) -> Model {
        Model {
            base_url: base_url.into(),
            ..models().remove(0)
        }
    }

    fn request() -> JudgeRequest {
        JudgeRequest {
            state: json!("I was charged twice. Please refund the extra charge."),
            questions: vec![
                (
                    "tone".into(),
                    Question::choice(
                        "What is the tone?",
                        &[("angry", "An upset message"), ("calm", "")],
                    ),
                ),
                (
                    "urgency".into(),
                    Question::score("How urgent?", &["Can wait", "This week", "Today"]),
                ),
                ("billing".into(), Question::noul("Is this about billing?")),
            ],
            cancel: None,
        }
    }

    const ANSWERS: &str = r#"{"model":"jev-1.14.0","answers":{
        "tone":{"type":"choice","choice":"calm","confidence":0.7,"probabilities":{"angry":0.2,"calm":0.8}},
        "urgency":{"type":"score","score":1.7,"confidence":0.55,"legend":{"0":"Can wait","1":"This week","2":"Today"},"probabilities":{"0":0.1,"1":0.1,"2":0.8}},
        "billing":{"type":"noul","noul":0.98}},
        "usage":{"input_tokens":120,"output_tokens":12}}"#;

    #[test]
    fn bundled_rows_are_judge_models() {
        let m = models();
        assert!(m.iter().all(|m| m.is_judge() && m.provider == "typesafe"));
        assert!(m.iter().any(|m| m.id == "jev-latest"));
    }

    #[test]
    fn body_has_the_system_one_shape() {
        let b = body(&jev(BASE_URL), &request());
        assert_eq!(b["model"], "jev-latest");
        assert_eq!(b["state"], request().state);
        let q = &b["questions"];
        assert_eq!(q["tone"]["type"], "choice");
        assert_eq!(q["tone"]["criteria"]["angry"], "An upset message");
        // An option without a description goes as null: read by its name alone.
        assert_eq!(q["tone"]["criteria"]["calm"], Value::Null);
        assert_eq!(
            q["urgency"]["criteria"],
            json!(["Can wait", "This week", "Today"])
        );
        assert_eq!(
            q["billing"],
            json!({"type": "noul", "instructions": "Is this about billing?"})
        );
    }

    #[tokio::test]
    async fn answers_come_back_typed_with_probabilities() {
        let (base, log) = serve(json_handler(|_| (200, ANSWERS.into()))).await;
        let auth = AuthStore::in_memory();
        auth.set_api_key("typesafe", "ts-key").unwrap();
        let out = judge(&auth, &jev(&base), &request()).await.unwrap();
        let rec = &log.lock().unwrap()[0];
        assert_eq!(rec.method, "POST");
        assert_eq!(rec.path, "/v1/systemone");
        assert!(rec.headers.contains("authorization: bearer ts-key"));
        assert_eq!(
            out.answers["tone"],
            Answer::Choice {
                choice: "calm".into(),
                probabilities: Some([("angry".into(), 0.2), ("calm".into(), 0.8)].into()),
                confidence: Some(0.7),
            }
        );
        assert_eq!(
            out.answers["urgency"],
            Answer::Score {
                score: 1.7,
                probabilities: Some(vec![0.1, 0.1, 0.8]),
                confidence: Some(0.55),
            }
        );
        assert_eq!(
            out.answers["billing"],
            Answer::Noul {
                yes: true,
                probability: Some(0.98),
            }
        );
        assert_eq!(out.model.as_deref(), Some("jev-1.14.0"));
        assert_eq!((out.usage.input, out.usage.output), (120, 12));
        assert!((out.usage.cost.total - 120.0 * 0.042 / 1e6).abs() < 1e-12);
    }

    #[tokio::test]
    async fn errors_name_the_status_and_the_invalid_field() {
        let (base, _) = serve(json_handler(|_| {
            (
                422,
                r#"{"detail":[{"loc":["body","questions","urgency","criteria"],"msg":"Field required","type":"missing","input":"secret state"}]}"#.into(),
            )
        }))
        .await;
        let auth = AuthStore::in_memory();
        auth.set_api_key("typesafe", "k").unwrap();
        let e = judge(&auth, &jev(&base), &request()).await.unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("422"), "{e}");
        assert!(
            e.contains("body.questions.urgency.criteria: Field required"),
            "{e}"
        );
        assert!(!e.contains("secret state"), "{e}");
    }

    #[tokio::test]
    async fn rate_limits_are_retried() {
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let c = calls.clone();
        let (base, _) = serve(Arc::new(move |_| {
            if c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                (
                    429,
                    "application/json".into(),
                    r#"{"detail":"slow down"}"#.into(),
                )
            } else {
                (200, "application/json".into(), ANSWERS.into())
            }
        }))
        .await;
        let auth = AuthStore::in_memory();
        auth.set_api_key("typesafe", "k").unwrap();
        let out = judge(&auth, &jev(&base), &request()).await.unwrap();
        assert_eq!(out.metrics.retries, 1);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn more_than_32_questions_go_in_chunks() {
        // Answers every noul it was asked, read back from the request body.
        let (base, log) = serve(json_handler(|r| {
            let body: Value = serde_json::from_str(&r.body).unwrap();
            let answers: Map<String, Value> = (body["questions"].as_object().unwrap().keys())
                .map(|k| (k.clone(), json!({"type": "noul", "noul": 0.1})))
                .collect();
            (200, json!({"model": "jev-1.14.0", "answers": answers, "usage": {"input_tokens": 10, "output_tokens": 1}}).to_string())
        }))
        .await;
        let auth = AuthStore::in_memory();
        auth.set_api_key("typesafe", "k").unwrap();
        let req = JudgeRequest {
            state: json!("s"),
            questions: (0..40)
                .map(|i| (format!("q{i}"), Question::noul("?")))
                .collect(),
            cancel: None,
        };
        let out = judge(&auth, &jev(&base), &req).await.unwrap();
        assert_eq!(log.lock().unwrap().len(), 2);
        assert_eq!(out.answers.len(), 40);
        assert_eq!(out.usage.input, 20);
        assert!(
            matches!(out.answers["q39"], Answer::Noul { yes: false, probability: Some(p) } if p == 0.1)
        );
    }

    #[test]
    fn a_missing_or_mistyped_answer_is_an_error() {
        let req = request();
        let mut v: Value = serde_json::from_str(ANSWERS).unwrap();
        v["answers"]["billing"] = json!({"type": "choice", "choice": "x"});
        assert!(decode(&req, &v).is_err());
        v["answers"].as_object_mut().unwrap().remove("billing");
        assert!(decode(&req, &v).is_err());
    }
}
