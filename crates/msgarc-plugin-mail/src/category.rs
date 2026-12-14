//! The category of a mail (ADR 0010): rules of the configuration first, then the built-in ones.
//!
//! A category is derived from the item record alone, `extra.headers` included, so that the host can
//! ask for it again for a stored mail. `docs/design/plugins.md`, "Categories of a mail", lists the
//! rules.

use msgarc_protocol::Item;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Changes whenever the built-in rules give a mail another category.
const BUILT_IN_VERSION: u32 = 1;

/// One `[[source.config.categories]]` entry. A mail that meets every condition given gets
/// `category`; a text condition is a part of the field, compared without regard to case.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub category: String,
    /// The mail has a header of this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// The value of `header` contains this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// The sender's address or name contains this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

/// The rules of one source.
pub struct Rules {
    rules: Vec<Rule>,
    built_in: bool,
}

impl Rules {
    /// The rules of `[source.config]`: `categories`, tried in their order, and after them the
    /// built-in rules unless `default_categories` is false.
    pub fn new(rules: Vec<Rule>, built_in: bool) -> Result<Rules, String> {
        for (position, rule) in rules.iter().enumerate() {
            let fail = |problem: &str| format!("categories[{position}]: {problem}");
            if msgarc_protocol::category_parts(&rule.category).is_none() {
                return Err(fail(&format!(
                    "{:?} is not a category (noise/NAME or auto/NAME)",
                    rule.category
                )));
            }
            let conditions = [&rule.header, &rule.sender, &rule.subject, &rule.folder];
            if conditions.iter().all(|condition| condition.is_none()) {
                return Err(fail("needs header, sender, subject or folder"));
            }
            if rule.value.is_some() && rule.header.is_none() {
                return Err(fail("value needs header"));
            }
            let given = [
                &rule.header,
                &rule.value,
                &rule.sender,
                &rule.subject,
                &rule.folder,
            ];
            if given.iter().any(|text| text.as_deref() == Some("")) {
                return Err(fail("a condition is empty"));
            }
        }
        Ok(Rules { rules, built_in })
    }

    /// Names these rules for `describe`: another text whenever a mail may get another category or
    /// other aliases.
    pub fn annotator(&self) -> String {
        let rules = serde_json::to_string(&(&self.rules, self.built_in)).expect("rules serialize");
        let hash = blake3::hash(rules.as_bytes()).to_hex();
        format!(
            "mail-{BUILT_IN_VERSION}-{}-{}",
            crate::mail::ALIASES_VERSION,
            &hash[..16]
        )
    }

    /// The category of the mail `item`, from its record alone.
    pub fn category(&self, item: &Item<Value>) -> Option<String> {
        let headers = headers(item);
        let header = |name: &str| {
            headers
                .iter()
                .find(|(found, _)| found == &name.to_lowercase())
                .map(|(_, value)| value.as_str())
        };
        let part_of =
            |wanted: &str, field: &str| field.to_lowercase().contains(&wanted.to_lowercase());
        let holds = |wanted: &Option<String>, field: Option<&str>| {
            wanted
                .as_deref()
                .is_none_or(|wanted| field.is_some_and(|field| part_of(wanted, field)))
        };
        let configured = self.rules.iter().find(|rule| {
            let named = rule.header.as_deref().map(header);
            named.is_none_or(|value| value.is_some())
                && holds(&rule.value, named.flatten())
                && (holds(&rule.sender, item.sender.id.as_deref())
                    || holds(&rule.sender, Some(&item.sender.name)))
                && holds(&rule.subject, item.title.as_deref())
                && holds(&rule.folder, item.folder.as_deref())
        });
        if let Some(rule) = configured {
            return Some(rule.category.clone());
        }
        if !self.built_in {
            return None;
        }
        let says =
            |name: &str, wanted: &str| header(name).is_some_and(|value| part_of(wanted, value));
        let category = if says("x-spam-flag", "yes") {
            "noise/spam"
        } else if says("content-type", "multipart/report")
            && says("content-type", "delivery-status")
        {
            "noise/bounce"
        } else if says("auto-submitted", "auto-replied") {
            "noise/autoreply"
        } else if header("x-gerrit-messagetype").is_some() {
            "auto/gerrit"
        } else if item.attachments.iter().any(|attachment| {
            attachment
                .mime
                .as_deref()
                .is_some_and(|mime| mime.to_lowercase().starts_with("text/calendar"))
        }) {
            "auto/calendar"
        } else {
            return None;
        };
        Some(category.to_string())
    }
}

/// The headers of `extra.headers`, the block as the mail has it: the name in lowercase, and the
/// value with the lines it goes on in.
fn headers(item: &Item<Value>) -> Vec<(String, String)> {
    let block = item
        .extra
        .as_ref()
        .and_then(|extra| extra["headers"].as_str())
        .unwrap_or("");
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in block.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_lowercase(), value.trim().to_string()));
        }
    }
    headers
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn mail(headers: &str) -> Item<Value> {
        serde_json::from_value(json!({
            "id": "m1", "container": {"id": "t1"},
            "sender": {"id": "review@gerrit.example.com", "name": "Kim (Code Review)"},
            "ts": "2026-11-27T10:00:00Z", "text": "본문", "title": "Change in msgarc[main]: fix",
            "folder": "INBOX/Reviews", "extra": {"headers": headers},
        }))
        .unwrap()
    }

    fn rule(category: &str, conditions: Value) -> Rule {
        let mut rule = conditions;
        rule["category"] = json!(category);
        serde_json::from_value(rule).unwrap()
    }

    fn built_in() -> Rules {
        Rules::new(vec![], true).unwrap()
    }

    #[test]
    fn the_built_in_rules_tell_what_a_machine_sent() {
        let rules = built_in();
        let of = |headers: &str| rules.category(&mail(headers));
        assert_eq!(of("From: kim@example.com\nSubject: 점심"), None);
        assert_eq!(
            of("From: review@example.com\nX-Gerrit-MessageType: newpatchset"),
            Some("auto/gerrit".to_string())
        );
        assert_eq!(
            of("x-spam-flag: YES\nSubject: 당첨"),
            Some("noise/spam".to_string()),
            "header names and values are compared without regard to case"
        );
        assert_eq!(of("X-Spam-Flag: NO"), None);
        assert_eq!(
            of("Auto-Submitted: auto-replied\nSubject: 부재중"),
            Some("noise/autoreply".to_string())
        );
        assert_eq!(
            of("Auto-Submitted: auto-generated"),
            None,
            "a generated mail may be a record"
        );
        assert_eq!(of("Auto-Submitted: no"), None);
        // The value of a header may go on in the next line.
        assert_eq!(
            of(
                "Content-Type: multipart/report;\n\treport-type=delivery-status;\n boundary=\"b\"\nSubject: Undelivered"
            ),
            Some("noise/bounce".to_string())
        );
        assert_eq!(
            of("Content-Type: multipart/report; report-type=disposition-notification"),
            None
        );
        assert_eq!(of("Content-Type: multipart/mixed"), None);
        // A header name inside a value is no header.
        assert_eq!(of("Subject: X-Gerrit-MessageType: newpatchset"), None);
    }

    #[test]
    fn an_invitation_is_told_by_its_attachment() {
        let mut invite = mail("From: kim@example.com");
        invite.attachments = vec![msgarc_protocol::Attachment {
            name: "invite.ics".to_string(),
            mime: Some("Text/Calendar; method=REQUEST".to_string()),
            ..Default::default()
        }];
        assert_eq!(
            built_in().category(&invite),
            Some("auto/calendar".to_string())
        );
        invite.attachments[0].mime = Some("application/pdf".to_string());
        assert_eq!(built_in().category(&invite), None);
    }

    #[test]
    fn a_mail_without_headers_in_its_record_has_no_built_in_category() {
        let mut bare = mail("");
        bare.extra = None;
        assert_eq!(built_in().category(&bare), None);
        bare.extra = Some(json!({"headers": null}));
        assert_eq!(built_in().category(&bare), None);
    }

    #[test]
    fn the_rules_of_the_configuration_come_first_and_all_their_conditions_hold() {
        let gerrit = "X-Gerrit-MessageType: comment\nList-Id: <reviews.example.com>";
        let rules = |rules: Vec<Rule>| Rules::new(rules, true).unwrap();
        let of = |rules: &Rules| rules.category(&mail(gerrit));

        // Before the built-in rule for the same mail.
        assert_eq!(
            of(&rules(vec![rule(
                "noise/review",
                json!({"header": "x-gerrit-messagetype"})
            )])),
            Some("noise/review".to_string())
        );
        // The first rule that matches decides.
        assert_eq!(
            of(&rules(vec![
                rule("auto/ticket", json!({"header": "X-JIRA-FingerPrint"})),
                rule(
                    "noise/bulk",
                    json!({"header": "List-Id", "value": "REVIEWS."})
                ),
                rule("noise/spam", json!({"folder": "inbox"})),
            ])),
            Some("noise/bulk".to_string())
        );
        // Every condition of a rule holds, or the rule does not apply.
        assert_eq!(
            of(&rules(vec![rule(
                "noise/bulk",
                json!({"header": "List-Id", "value": "announce"})
            )])),
            Some("auto/gerrit".to_string()),
            "the built-in rule, since the configured one does not match"
        );
        for (conditions, matches) in [
            (json!({"sender": "GERRIT.example"}), true),
            (json!({"sender": "code review"}), true),
            (json!({"sender": "jira"}), false),
            (json!({"subject": "change in"}), true),
            (json!({"subject": "change in", "folder": "junk"}), false),
            (json!({"folder": "reviews"}), true),
            (
                json!({"folder": "reviews", "sender": "kim", "header": "list-id"}),
                true,
            ),
        ] {
            let found = of(&rules(vec![rule("noise/x", conditions.clone())]));
            assert_eq!(found.as_deref() == Some("noise/x"), matches, "{conditions}");
        }
    }

    #[test]
    fn without_the_built_in_rules_only_the_configuration_decides() {
        let none = Rules::new(vec![], false).unwrap();
        assert_eq!(none.category(&mail("X-Gerrit-MessageType: comment")), None);
        let own = Rules::new(vec![rule("noise/spam", json!({"folder": "inbox"}))], false).unwrap();
        assert_eq!(
            own.category(&mail("X-Gerrit-MessageType: comment")),
            Some("noise/spam".to_string())
        );
    }

    #[test]
    fn rules_that_cannot_be_applied_are_refused() {
        let refused = |value: Value| {
            let rules: Vec<Rule> = serde_json::from_value(json!([value])).unwrap();
            Rules::new(rules, true).err().expect("refused")
        };
        assert!(refused(json!({"category": "junk/x", "folder": "a"})).contains("junk/x"));
        assert!(refused(json!({"category": "noise", "folder": "a"})).contains("noise"));
        assert!(refused(json!({"category": "noise/spam"})).contains("needs"));
        assert!(refused(json!({"category": "noise/spam", "value": "x"})).contains("needs"));
        assert!(
            refused(json!({"category": "noise/spam", "sender": "a", "value": "x"}))
                .contains("value needs header")
        );
        assert!(refused(json!({"category": "noise/spam", "sender": ""})).contains("empty"));
        assert!(
            serde_json::from_value::<Rule>(json!({"category": "noise/spam", "from": "a"})).is_err(),
            "an unknown condition would match every mail"
        );
    }

    #[test]
    fn the_annotator_changes_with_the_rules_and_only_with_them() {
        let spam = || rule("noise/spam", json!({"folder": "junk"}));
        let name = |rules: Vec<Rule>, built_in| Rules::new(rules, built_in).unwrap().annotator();
        assert_eq!(name(vec![spam()], true), name(vec![spam()], true));
        let aliases = format!("mail-{BUILT_IN_VERSION}-{}-", crate::mail::ALIASES_VERSION);
        assert!(
            name(vec![], true).starts_with(&aliases),
            "other aliases have the host ask again as well"
        );
        assert_ne!(name(vec![spam()], true), name(vec![], true));
        assert_ne!(name(vec![spam()], true), name(vec![spam()], false));
        assert_ne!(
            name(vec![spam()], true),
            name(vec![rule("noise/spam", json!({"folder": "spam"}))], true)
        );
        assert_ne!(
            name(
                vec![spam(), rule("auto/bot", json!({"sender": "bot"}))],
                true
            ),
            name(
                vec![rule("auto/bot", json!({"sender": "bot"})), spam()],
                true
            ),
            "the order decides which rule comes first"
        );
    }
}
