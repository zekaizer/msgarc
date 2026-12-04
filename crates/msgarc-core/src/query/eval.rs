//! The evaluation of the rankings: the questions of an evaluation set and how each ranking scored on
//! one.

use serde::{Deserialize, Serialize};

use super::contract::{SearchArgs, Semantic};

/// Which rankings a search uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ranking {
    Keyword,
    Semantic,
    Hybrid,
}

/// One question of an evaluation set, in the format of `eval/corpus/queries/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalQuery {
    pub id: String,
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    pub search: SearchArgs,
    /// The items that hold the answer.
    #[serde(default)]
    pub relevant: Vec<ItemRef>,
    /// The scope to search in; the CLI's view when absent.
    #[serde(default)]
    pub scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemRef {
    pub source: String,
    pub id: String,
}

/// How one ranking did on one question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalScore {
    pub ranking: Ranking,
    /// The share of the relevant items among the lines of the hits.
    pub recall_lines: f64,
    /// The share of the relevant items that the hits mark as matched: their anchors and their lines
    /// with `hit`.
    pub recall_matched: f64,
    /// The reciprocal rank of the first hit whose lines hold a relevant item.
    pub reciprocal_rank: f64,
    pub semantic: Semantic,
}
