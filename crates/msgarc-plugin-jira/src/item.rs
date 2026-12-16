//! An issue as protocol items: its creation, its comments and its changes of kept fields.

use msgarc_protocol::{Container, Item, Sender};
use serde_json::{Map, Value, json};

use crate::config::Kept;
use crate::jira::{History, Issue, Ms, Person};
use crate::wiki::plain;

/// Names how `category` decides; another text makes the host ask `annotate` again.
pub(crate) const ANNOTATOR: &str = "jira-1";
pub(crate) const MAX_TEXT_CHARS: usize = 1_000_000;
/// Keys, summaries, names, and the values in `extra`.
pub(crate) const MAX_NAME_CHARS: usize = 1_000;
/// One side of a change line.
const MAX_VALUE_CHARS: usize = 10_000;
/// A character takes at most 6 bytes in JSON (`\u0001`). The text and at most 24 bounded strings
/// fit a line by construction, so no item needs shrinking.
const _: () =
    assert!(MAX_TEXT_CHARS * 6 + 24 * MAX_NAME_CHARS * 6 + 4096 < msgarc_protocol::MAX_LINE_BYTES);
/// The sender of an item whose author Jira does not name.
const UNKNOWN: &str = "(unknown)";
/// An empty side of a change line.
const NONE: &str = "(none)";

/// The kinds of items an issue yields: the only list of them. The prefix makes the item id, and
/// the kind alone decides the category, so `fetch` and `annotate` cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Issue,
    Comment,
    Change,
}

impl Kind {
    const ALL: [Kind; 3] = [Kind::Issue, Kind::Comment, Kind::Change];

    fn prefix(self) -> &'static str {
        match self {
            Kind::Issue => "i:",
            Kind::Comment => "c:",
            Kind::Change => "h:",
        }
    }

    fn id(self, jira_id: u64) -> String {
        format!("{}{jira_id}", self.prefix())
    }

    /// An issue and its changes are records a machine keeps; a comment is a message between people.
    fn category(self) -> Option<String> {
        match self {
            Kind::Issue | Kind::Change => Some("auto/ticket".to_string()),
            Kind::Comment => None,
        }
    }
}

/// The items of one issue, and the ids of those whose text was cut.
#[derive(Debug, Default)]
pub(crate) struct Built {
    pub items: Vec<Item<Value>>,
    pub cut: Vec<String>,
}

/// The creation item, then comments and changes by time. The same issue gives the same bytes.
pub(crate) fn items(issue: &Issue, kept: &Kept) -> Built {
    let mut built = Built::default();
    let container = Container {
        id: issue.id.0.to_string(),
        aliases: Vec::new(),
        name: Some(first(
            &format!("{} {}", issue.key, issue.summary),
            MAX_NAME_CHARS,
        )),
    };
    let security = issue.security.as_ref().map(|level| {
        json!({"id": first(&level.id, MAX_NAME_CHARS), "name": first(&level.name, MAX_NAME_CHARS)})
    });
    let mut item = |kind: Kind,
                    jira_id: u64,
                    author: Option<&Person>,
                    ts: &str,
                    text: String,
                    title: Option<String>,
                    mut extra: Map<String, Value>| {
        let id = kind.id(jira_id);
        if let Some(security) = &security {
            extra.insert("security".to_string(), security.clone());
        }
        let cut = text.chars().count() > MAX_TEXT_CHARS;
        if cut {
            built.cut.push(id.clone());
        }
        Item {
            id,
            reference: None,
            container: container.clone(),
            sender: sender(author),
            ts: ts.to_string(),
            seq: None,
            text: if cut {
                first(&text, MAX_TEXT_CHARS)
            } else {
                text
            },
            title,
            reply_to: None,
            attachments: vec![],
            recipients: vec![],
            folder: None,
            extra: (!extra.is_empty()).then_some(Value::Object(extra)),
            restrictions: vec![],
            category: kind.category(),
            edited_ts: None,
            reactions: None,
        }
    };

    let key = original(issue, "Key", Some(&issue.key)).unwrap_or_default();
    let summary = original(issue, "summary", Some(&issue.summary)).unwrap_or_default();
    let description = original(issue, "description", issue.description.as_deref());
    let creation = item(
        Kind::Issue,
        issue.id.0,
        issue.creator.as_ref(),
        &issue.created.text,
        plain(description.unwrap_or_default()),
        Some(first(&format!("{key} {summary}"), MAX_NAME_CHARS)),
        Map::new(),
    );

    let mut later: Vec<(Ms, u8, u64, Item<Value>)> = vec![];
    for comment in &issue.comments.list {
        let mut extra = Map::new();
        if let Some(visibility) = &comment.visibility {
            extra.insert(
                "visibility".to_string(),
                json!({"type": first(&visibility.kind, MAX_NAME_CHARS), "value": first(&visibility.value, MAX_NAME_CHARS)}),
            );
        }
        let next = item(
            Kind::Comment,
            comment.id,
            comment.author.as_ref(),
            &comment.created.text,
            plain(&comment.body),
            None,
            extra,
        );
        later.push((comment.created.ms, 0, comment.id, next));
    }
    for history in &issue.history {
        if let Some(text) = change_text(history, kept) {
            let next = item(
                Kind::Change,
                history.id,
                history.author.as_ref(),
                &history.created.text,
                text,
                None,
                Map::new(),
            );
            later.push((history.created.ms, 1, history.id, next));
        }
    }
    later.sort_by_key(|(ms, rank, id, _)| (*ms, *rank, *id));
    built.items = std::iter::once(creation)
        .chain(later.into_iter().map(|(_, _, _, item)| item))
        .collect();
    built
}

/// The category of a stored item from its id alone: what `fetch` wrote for the same item.
pub(crate) fn category(id: &str) -> Option<String> {
    Kind::ALL
        .into_iter()
        .find(|kind| id.starts_with(kind.prefix()))
        .and_then(Kind::category)
}

/// The value `field` had when the issue was created: the old value of its first change, or
/// `current` when it never changed. A custom field of the same name is another field.
fn original<'a>(issue: &'a Issue, field: &str, current: Option<&'a str>) -> Option<&'a str> {
    issue
        .history
        .iter()
        .flat_map(|history| &history.changes)
        .find(|change| !change.custom && change.field.eq_ignore_ascii_case(field))
        .map_or(current, |change| change.from.as_deref())
}

/// One line per change of a kept field, by field name regardless of case, then old and new
/// value, so that Jira's order does not change the text; None when the history changed none.
fn change_text(history: &History, kept: &Kept) -> Option<String> {
    let value = |text: Option<&str>| match text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => first(&text.replace(['\r', '\n'], " "), MAX_VALUE_CHARS),
        None => NONE.to_string(),
    };
    let mut changes: Vec<_> = history
        .changes
        .iter()
        .filter(|change| !change.custom && kept.keeps(&change.field))
        .collect();
    changes.sort_by_key(|change| (change.field.to_lowercase(), &change.from, &change.to));
    let lines: Vec<String> = changes
        .into_iter()
        .map(|change| {
            if change.field.eq_ignore_ascii_case("description") {
                let text = plain(change.to.as_deref().unwrap_or_default());
                let text = if text.is_empty() {
                    NONE.to_string()
                } else {
                    text
                };
                format!("{}: {text}", change.field)
            } else {
                format!(
                    "{}: {} → {}",
                    change.field,
                    value(change.from.as_deref()),
                    value(change.to.as_deref())
                )
            }
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn sender(person: Option<&Person>) -> Sender {
    match person {
        Some(person) => Sender {
            id: Some(first(&person.key, MAX_NAME_CHARS)),
            name: first(&person.name, MAX_NAME_CHARS),
        },
        None => Sender {
            id: None,
            name: UNKNOWN.to_string(),
        },
    }
}

/// The first `chars` characters of `text`.
pub(crate) fn first(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

#[cfg(test)]
mod tests {
    use msgarc_protocol::{MAX_LINE_BYTES, Record};
    use serde_json::json;

    use super::*;
    use crate::config::Config;
    use crate::jira::tests::{search_answer, user};
    use crate::jira::{History, Stamp, parse_search};

    fn kept(fields: Option<Value>) -> Kept {
        let mut config = json!({"base_url": "https://jira.example.com", "jql": "project = OPS"});
        if let Some(fields) = fields {
            config["fields"] = fields;
        }
        Config::parse(config).unwrap().kept
    }

    fn issue(answer: Value) -> Issue {
        parse_search(&answer.to_string()).unwrap().issues.remove(0)
    }

    fn ids(built: &Built) -> Vec<&str> {
        built.items.iter().map(|item| item.id.as_str()).collect()
    }

    fn line(item: &Item<Value>) -> String {
        serde_json::to_string(&Record::Item(Box::new(item.clone()))).unwrap()
    }

    #[test]
    fn an_issue_becomes_its_creation_its_comments_and_its_kept_changes() {
        let built = items(&issue(search_answer()), &kept(None));
        assert_eq!(
            ids(&built),
            ["i:10001", "h:30001", "c:20001", "h:30002", "c:20002"]
        );
        assert!(built.cut.is_empty());
        let lines: Vec<String> = built.items.iter().map(line).collect();
        assert_eq!(
            lines[0],
            r#"{"type":"item","id":"i:10001","container":{"id":"10001","name":"OPS-7 Login page returns 500"},"sender":{"id":"ada","name":"Ada Example"},"ts":"2026-11-02T09:15:04.000+00:00","text":"Steps:\n- open /login","title":"DEMO-3 Login page returns 500","extra":{"security":{"id":"10100","name":"Internal"}},"category":"auto/ticket"}"#
        );
        assert_eq!(
            lines[1],
            r#"{"type":"item","id":"h:30001","container":{"id":"10001","name":"OPS-7 Login page returns 500"},"sender":{"id":"ada","name":"Ada Example"},"ts":"2026-11-02T09:20:00.000+00:00","text":"Key: DEMO-3 → OPS-7","extra":{"security":{"id":"10100","name":"Internal"}},"category":"auto/ticket"}"#
        );
        assert_eq!(
            lines[2],
            r#"{"type":"item","id":"c:20001","container":{"id":"10001","name":"OPS-7 Login page returns 500"},"sender":{"name":"(unknown)"},"ts":"2026-11-02T10:00:00.000+00:00","text":"first, by nobody","extra":{"security":{"id":"10100","name":"Internal"}}}"#
        );
        assert_eq!(
            lines[3],
            r#"{"type":"item","id":"h:30002","container":{"id":"10001","name":"OPS-7 Login page returns 500"},"sender":{"id":"bob","name":"Bob Example"},"ts":"2026-11-02T10:05:00.000+00:00","text":"status: Open → In Progress","extra":{"security":{"id":"10100","name":"Internal"}},"category":"auto/ticket"}"#
        );
        assert_eq!(
            lines[4],
            r#"{"type":"item","id":"c:20002","container":{"id":"10001","name":"OPS-7 Login page returns 500"},"sender":{"id":"bob","name":"Bob Example"},"ts":"2026-11-02T11:00:00.000+00:00","text":"second","extra":{"security":{"id":"10100","name":"Internal"},"visibility":{"type":"role","value":"Developers"}}}"#
        );
    }

    #[test]
    fn the_same_issue_gives_the_same_bytes() {
        let issue = issue(search_answer());
        let first: Vec<String> = items(&issue, &kept(None)).items.iter().map(line).collect();
        let second: Vec<String> = items(&issue, &kept(None)).items.iter().map(line).collect();
        assert_eq!(first, second);
    }

    fn history(id: u64, at: &str, changes: &[(&str, &str, Option<&str>, Option<&str>)]) -> History {
        History {
            id,
            author: None,
            created: Stamp::parse(at).unwrap(),
            changes: changes
                .iter()
                .map(|(field, kind, from, to)| crate::jira::Change {
                    field: field.to_string(),
                    custom: *kind == "custom",
                    from: from.map(str::to_string),
                    to: to.map(str::to_string),
                })
                .collect(),
        }
    }

    #[test]
    fn the_creation_item_holds_the_first_values_of_key_summary_and_description() {
        let mut moved = issue(search_answer());
        moved.key = "OPS-9".to_string();
        moved.summary = "Login fails on Safari".to_string();
        moved.description = Some("*now* set".to_string());
        moved.history = vec![
            history(
                1,
                "2026-11-02T09:16:00Z",
                &[
                    ("Key", "jira", Some("DEMO-1"), Some("DEMO-2")),
                    ("summary", "custom", Some("a custom summary"), Some("x")),
                ],
            ),
            history(
                2,
                "2026-11-02T09:17:00Z",
                &[(
                    "summary",
                    "jira",
                    Some("Login fails"),
                    Some("Login fails on Safari"),
                )],
            ),
            history(
                3,
                "2026-11-02T09:18:00Z",
                &[
                    ("Key", "jira", Some("DEMO-2"), Some("OPS-9")),
                    ("description", "jira", None, Some("*now* set")),
                ],
            ),
        ];
        let creation = &items(&moved, &kept(None)).items[0];
        assert_eq!(creation.title.as_deref(), Some("DEMO-1 Login fails"));
        assert_eq!(creation.text, "");
        assert_eq!(
            creation.container.name.as_deref(),
            Some("OPS-9 Login fails on Safari")
        );

        let mut untouched = issue(search_answer());
        untouched.history.clear();
        let creation = &items(&untouched, &kept(None)).items[0];
        assert_eq!(
            creation.title.as_deref(),
            Some("OPS-7 Login page returns 500")
        );
        assert_eq!(creation.text, "Steps:\n- open /login");
    }

    #[test]
    fn the_first_values_come_from_the_earliest_change_whatever_its_id() {
        // A history that was imported may carry a lower id than an earlier one.
        let mut answer = search_answer();
        answer["issues"][0]["changelog"]["histories"] = json!([
            {"id": "1", "author": user("bob", "Bob Example"), "created": "2026-11-02T09:18:00.000+0000",
             "items": [{"field": "Key", "fieldtype": "jira", "fromString": "DEMO-2", "toString": "OPS-7"}]},
            {"id": "2", "author": user("ada", "Ada Example"), "created": "2026-11-02T09:16:00.000+0000",
             "items": [{"field": "Key", "fieldtype": "jira", "fromString": "DEMO-1", "toString": "DEMO-2"}]},
        ]);
        let built = items(&issue(answer), &kept(None));
        assert_eq!(
            built.items[0].title.as_deref(),
            Some("DEMO-1 Login page returns 500")
        );
    }

    #[test]
    fn the_first_values_are_found_whatever_the_case_of_the_field() {
        let mut moved = issue(search_answer());
        moved.history = vec![history(
            1,
            "2026-11-02T09:16:00Z",
            &[
                ("KEY", "jira", Some("DEMO-1"), Some("OPS-7")),
                ("Summary", "jira", Some("Login fails"), Some("x")),
                ("DESCRIPTION", "jira", Some("*was* empty"), Some("y")),
            ],
        )];
        let creation = &items(&moved, &kept(None)).items[0];
        assert_eq!(creation.title.as_deref(), Some("DEMO-1 Login fails"));
        assert_eq!(creation.text, "was empty");
    }

    #[test]
    fn an_issue_without_a_creator_is_created_by_no_one_known() {
        let mut answer = search_answer();
        answer["issues"][0]["fields"]
            .as_object_mut()
            .unwrap()
            .remove("creator");
        let creation = items(&issue(answer), &kept(None)).items.remove(0);
        assert_eq!(creation.id, "i:10001");
        assert_eq!(creation.sender.id, None);
        assert_eq!(creation.sender.name, "(unknown)");
    }

    #[test]
    fn a_change_item_holds_one_line_per_kept_field() {
        let mut edited = issue(search_answer());
        edited.comments.list.clear();
        let long = "v".repeat(10_050);
        edited.history = vec![
            history(
                1,
                "2026-11-02T09:16:00Z",
                &[
                    ("assignee", "jira", None, Some("Ada Example")),
                    ("labels", "jira", Some("a"), Some("b")),
                    ("Fix Version", "jira", Some("1.0"), Some("")),
                    ("summary", "jira", Some("two\nlines"), Some(long.as_str())),
                ],
            ),
            history(
                2,
                "2026-11-02T09:17:00Z",
                &[(
                    "description",
                    "jira",
                    Some("old"),
                    Some("h1. New\n*bold* text"),
                )],
            ),
            history(
                3,
                "2026-11-02T09:18:00Z",
                &[("Comment", "jira", Some("deleted words"), None)],
            ),
            history(
                4,
                "2026-11-02T09:19:00Z",
                &[("labels", "jira", Some("b"), Some("c"))],
            ),
            history(
                5,
                "2026-11-02T09:20:00Z",
                &[("Status", "custom", Some("x"), Some("y"))],
            ),
        ];
        let built = items(&edited, &kept(None));
        assert_eq!(ids(&built), ["i:10001", "h:1", "h:2"]);
        let first = &built.items[1];
        assert_eq!(first.sender.name, "(unknown)");
        assert_eq!(first.sender.id, None);
        assert_eq!(
            first.text,
            format!(
                "assignee: (none) → Ada Example\nFix Version: 1.0 → (none)\nsummary: two lines → {}",
                "v".repeat(10_000)
            )
        );
        assert_eq!(built.items[2].text, "description: New\nbold text");

        let built = items(&edited, &kept(Some(json!(["LABELS", "status"]))));
        assert_eq!(ids(&built), ["i:10001", "h:1", "h:4"]);
        assert_eq!(built.items[1].text, "labels: a → b");
        assert!(
            !built
                .items
                .iter()
                .any(|item| item.text.contains("deleted words"))
        );
    }

    #[test]
    fn a_side_of_a_change_line_has_no_line_break_and_no_padding_and_an_empty_one_is_none() {
        let mut edited = issue(search_answer());
        edited.comments.list.clear();
        edited.history = vec![
            history(
                1,
                "2026-11-02T09:16:00Z",
                &[
                    ("assignee", "jira", Some("  Ada Example "), Some("   ")),
                    ("summary", "jira", Some("two\r\nlines\rhere"), Some("x")),
                ],
            ),
            history(
                2,
                "2026-11-02T09:17:00Z",
                &[("Description", "jira", Some("old"), Some("*new* text"))],
            ),
            history(
                3,
                "2026-11-02T09:18:00Z",
                &[("description", "jira", Some("old"), Some("  "))],
            ),
        ];
        let built = items(&edited, &kept(None));
        let texts: Vec<&str> = built.items[1..]
            .iter()
            .map(|item| item.text.as_str())
            .collect();
        assert_eq!(
            texts,
            [
                "assignee: Ada Example → (none)\nsummary: two  lines here → x",
                "Description: new text",
                "description: (none)",
            ]
        );
    }

    #[test]
    fn the_lines_of_a_change_do_not_depend_on_jiras_order() {
        let mut edited = issue(search_answer());
        edited.comments.list.clear();
        edited.history = vec![history(
            1,
            "2026-11-02T09:16:00Z",
            &[
                ("status", "jira", Some("Open"), Some("Done")),
                ("Fix Version", "jira", None, Some("2.0")),
                ("assignee", "jira", None, Some("Ada Example")),
                ("Fix Version", "jira", None, Some("1.0")),
            ],
        )];
        let mut reversed = edited.clone();
        reversed.history[0].changes.reverse();
        let text = |issue: &Issue| items(issue, &kept(None)).items[1].text.clone();
        assert_eq!(
            text(&edited),
            "assignee: (none) → Ada Example\nFix Version: (none) → 1.0\nFix Version: (none) → 2.0\nstatus: Open → Done"
        );
        assert_eq!(text(&edited), text(&reversed));
    }

    #[test]
    fn a_text_over_the_limit_is_cut_and_named() {
        let mut long = issue(search_answer());
        long.history.clear();
        long.description = Some("é".repeat(MAX_TEXT_CHARS + 5));
        long.comments.list[0].body = "c".repeat(MAX_TEXT_CHARS);
        let built = items(&long, &kept(None));
        assert_eq!(built.items[0].text.chars().count(), MAX_TEXT_CHARS);
        assert_eq!(built.items[1].text.chars().count(), MAX_TEXT_CHARS);
        assert_eq!(built.cut, ["i:10001"]);
    }

    #[test]
    fn every_item_fits_its_line_whatever_its_fields_hold() {
        let worst = |n: usize| "\u{1}".repeat(n);
        let person = json!({"key": worst(5_000), "name": "x", "displayName": worst(5_000)});
        let mut answer = search_answer();
        let issue_json = &mut answer["issues"][0];
        issue_json["key"] = json!(worst(5_000));
        issue_json["fields"]["summary"] = json!(worst(5_000));
        issue_json["fields"]["description"] = json!(worst(MAX_TEXT_CHARS * 2));
        issue_json["fields"]["creator"] = person.clone();
        issue_json["fields"]["security"] = json!({"id": worst(5_000), "name": worst(5_000)});
        issue_json["fields"]["comment"]["comments"][0]["author"] = person.clone();
        issue_json["fields"]["comment"]["comments"][0]["body"] = json!(worst(MAX_TEXT_CHARS * 2));
        issue_json["fields"]["comment"]["comments"][0]["visibility"] =
            json!({"type": worst(5_000), "value": worst(5_000)});
        let change = json!({"field": "summary", "fieldtype": "jira", "fromString": worst(20_000), "toString": worst(20_000)});
        issue_json["changelog"]["histories"][0]["author"] = person;
        issue_json["changelog"]["histories"][0]["items"] = json!(vec![change; 200]);
        let built = items(&issue(answer), &kept(None));
        assert_eq!(built.items.len(), 5);
        for item in &built.items {
            let length = line(item).len();
            assert!(length < MAX_LINE_BYTES, "{} is {length} bytes", item.id);
        }
    }

    #[test]
    fn fetch_and_annotate_give_the_same_category() {
        let built = items(&issue(search_answer()), &kept(None));
        for kind in Kind::ALL {
            let of_kind: Vec<&Item<Value>> = built
                .items
                .iter()
                .filter(|item| match kind {
                    Kind::Issue => item.id.starts_with("i:"),
                    Kind::Comment => item.id.starts_with("c:"),
                    Kind::Change => item.id.starts_with("h:"),
                })
                .collect();
            assert!(!of_kind.is_empty(), "{kind:?}");
            for item in of_kind {
                assert_eq!(category(&item.id), item.category, "{}", item.id);
            }
        }
        assert_eq!(category("i:1").as_deref(), Some("auto/ticket"));
        assert_eq!(category("h:1").as_deref(), Some("auto/ticket"));
        assert_eq!(category("c:1"), None);
        assert_eq!(category("x:1"), None);
    }

    #[test]
    fn a_comment_by_a_named_user_keeps_the_users_key() {
        let mut answer = search_answer();
        answer["issues"][0]["fields"]["comment"]["comments"][1]["author"] =
            user("cy", "Cy Example");
        let built = items(&issue(answer), &kept(None));
        let comment: &Item<Value> = built.items.iter().find(|i| i.id == "c:20001").unwrap();
        assert_eq!(comment.sender.id.as_deref(), Some("cy"));
        assert_eq!(comment.sender.name, "Cy Example");
    }
}
