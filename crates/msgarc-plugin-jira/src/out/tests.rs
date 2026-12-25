use serde_json::json;

use super::*;

fn lines(out: &Out<Vec<u8>>) -> Vec<Value> {
    std::str::from_utf8(&out.w)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn a_blocking_operation_follows_a_line() {
    let mut out = Out::new(Vec::new());
    out.before_blocking(|| "first".to_string()).unwrap();
    assert!(lines(&out).is_empty());
    out.before_blocking(|| "second".to_string()).unwrap();
    out.before_blocking(|| "third".to_string()).unwrap();
    out.log("info", "progress").unwrap();
    out.before_blocking(|| "fourth".to_string()).unwrap();
    let msgs: Vec<String> = lines(&out)
        .iter()
        .map(|line| line["msg"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(msgs.len(), 3);
    assert!(msgs[0].contains("second") && msgs[1].contains("third"));
    assert_eq!(msgs[2], "progress");
}

#[test]
fn no_log_record_holds_the_token_or_the_start_of_it_that_a_cut_left() {
    let token = "pat-6f1d0e2c9b8a";
    let mut out = Out::new(Vec::new()).hiding(Some(token.to_string()));
    out.log(
        "warn",
        &format!("403: Authorization: Bearer {token}; again {token}{token}, cut pat-6f, short pat-6 stays"),
    )
    .unwrap();
    assert_eq!(
        lines(&out)[0]["msg"],
        "403: Authorization: Bearer ***; again ******, cut ***, short pat-6 stays"
    );
    assert_eq!(
        out.hide(&format!("{token} at the start")),
        "*** at the start"
    );
    assert_eq!(out.hide("한글 pat-6f1d0e 끝"), "한글 *** 끝");
    out.record(&json!({"type": "item", "text": token})).unwrap();
    assert_eq!(lines(&out)[1]["text"], token, "an item is Jira's data");

    let plain = Out::new(Vec::new());
    assert_eq!(plain.hide("pat-6f1d0e2c9b8a"), "pat-6f1d0e2c9b8a");
}
