//! OWNER: RouterCore. Typed judgements: a state plus named questions in, one typed answer per question out
//! (TypeSafe's System One shape). `Llm::judge` sends them to a judge-only model (`Model::is_judge`, Jev);
//! core's `judge.rs` also asks chat models and reads their JSON reply into the same answers.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{RequestMetrics, Usage};

/// Most Choice options and Score levels a question may have (System One limits).
pub const MAX_OPTIONS: usize = 255;
pub const MAX_LEVELS: usize = 10;

/// One typed question about the request's state.
#[derive(Clone, Debug, PartialEq)]
pub enum Question {
    /// Picks one of `options`: (name, when it applies; empty = the name alone).
    Choice {
        instructions: String,
        options: Vec<(String, String)>,
    },
    /// Rates the state on ordered `levels`, the first being level 0.
    Score {
        instructions: String,
        levels: Vec<String>,
    },
    /// Whether the statement or yes/no question holds; `yes`/`no` say what counts as each (optional).
    Noul {
        instructions: String,
        yes: Option<String>,
        no: Option<String>,
    },
}

impl Question {
    pub fn choice(instructions: &str, options: &[(&str, &str)]) -> Self {
        Self::Choice {
            instructions: instructions.into(),
            options: options
                .iter()
                .map(|(n, d)| (n.to_string(), d.to_string()))
                .collect(),
        }
    }

    pub fn score(instructions: &str, levels: &[&str]) -> Self {
        Self::Score {
            instructions: instructions.into(),
            levels: levels.iter().map(|l| l.to_string()).collect(),
        }
    }

    pub fn noul(instructions: &str) -> Self {
        Self::Noul {
            instructions: instructions.into(),
            yes: None,
            no: None,
        }
    }

    /// `choice`, `score` or `noul` (the System One type name).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Choice { .. } => "choice",
            Self::Score { .. } => "score",
            Self::Noul { .. } => "noul",
        }
    }
}

/// One `Llm::judge` call.
#[derive(Clone, Debug, Default)]
pub struct JudgeRequest {
    /// What every question is about: text (a JSON string) or structured JSON.
    pub state: Value,
    /// Named questions; answers come back under the same names.
    pub questions: Vec<(String, Question)>,
    pub cancel: Option<CancellationToken>,
}

impl JudgeRequest {
    /// At least one question, unique non-empty names, and options and levels within the System One limits.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.questions.is_empty(), "a judgement needs a question");
        let mut seen = HashSet::new();
        for (name, q) in &self.questions {
            anyhow::ensure!(!name.trim().is_empty(), "a question name is empty");
            anyhow::ensure!(seen.insert(name), "question name `{name}` is used twice");
            match q {
                Question::Choice { options, .. } => {
                    anyhow::ensure!(
                        (1..=MAX_OPTIONS).contains(&options.len()),
                        "choice `{name}` needs 1 to {MAX_OPTIONS} options"
                    );
                    let names: HashSet<_> = options.iter().map(|(n, _)| n).collect();
                    anyhow::ensure!(
                        names.len() == options.len() && !names.iter().any(|n| n.is_empty()),
                        "choice `{name}` has an empty or repeated option name"
                    );
                }
                Question::Score { levels, .. } => anyhow::ensure!(
                    (1..=MAX_LEVELS).contains(&levels.len()),
                    "score `{name}` needs 1 to {MAX_LEVELS} levels"
                ),
                Question::Noul { .. } => {}
            }
        }
        Ok(())
    }
}

/// The typed answer to one question. `probabilities` and `confidence` come from a judge-only model; a chat
/// model gives neither (None), only its pick.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Choice {
        /// One of the question's option names.
        choice: String,
        /// Per option name, summing to about 1.
        probabilities: Option<BTreeMap<String, f64>>,
        /// 0 (spread evenly) to 1 (all on one option).
        confidence: Option<f64>,
    },
    Score {
        /// Level, 0 to levels - 1. From a judge-only model it is the probability-weighted mean, so it may fall
        /// between levels; from a chat model it is a whole level.
        score: f64,
        /// Per level, index = level.
        probabilities: Option<Vec<f64>>,
        confidence: Option<f64>,
    },
    Noul {
        /// The more likely side (`probability` >= 0.5 for a judge-only model).
        yes: bool,
        /// Probability of yes, 0 to 1 (no separate confidence: near 0.5 is unsure).
        probability: Option<f64>,
    },
}

impl Answer {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Choice { .. } => "choice",
            Self::Score { .. } => "score",
            Self::Noul { .. } => "noul",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct JudgeResult {
    /// Keyed by question name; every question of the request has its answer.
    pub answers: BTreeMap<String, Answer>,
    /// Tokens and cost at the model's catalog rates.
    pub usage: Usage,
    /// Model id the provider reports having answered (an alias resolves to a version).
    pub model: Option<String>,
    pub metrics: RequestMetrics,
}
