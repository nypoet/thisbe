//! What a request to a shared model may contain.
//!
//! Both sides build it anew from a fixed list, so nothing unexpected reaches the owner's models, such as
//! an address it would fetch.

use serde_json::{Map, Value};

use super::Refusal;
use crate::scan::{is_named_secret, scan_code};
use crate::settings::Settings;

const KEPT: [&str; 17] = [
    "model",
    "messages",
    "tools",
    "tool_choice",
    "response_format",
    "temperature",
    "top_p",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "seed",
    "stream",
    "stream_options",
    "no_think",
    "chat_template_kwargs",
    "frequency_penalty",
    "presence_penalty",
];
const KEPT_IN_MESSAGES: [&str; 5] = ["role", "content", "name", "tool_calls", "tool_call_id"];

pub(super) fn clean(body: Map<String, Value>) -> Result<Map<String, Value>, Refusal> {
    let mut body = keep(body, &KEPT);
    let text = |value: Option<&Value>| value.and_then(Value::as_str).is_some_and(|text| !text.is_empty());
    let stream = body.get("stream").is_none_or(Value::is_boolean);
    let messages = body.get_mut("messages").and_then(Value::as_array_mut);
    let messages = messages
        .filter(|all| !all.is_empty())
        .ok_or(Refusal::NotSupported)?;
    for message in messages {
        let Value::Object(old) = message.take() else {
            return Err(Refusal::NotSupported);
        };
        let new = keep(old, &KEPT_IN_MESSAGES);
        if !text(new.get("role")) || !new.get("content").is_none_or(is_text) {
            return Err(Refusal::NotSupported);
        }
        *message = Value::Object(new);
    }
    match stream && text(body.get("model")) {
        true => Ok(body),
        false => Err(Refusal::NotSupported),
    }
}

/// The same request in the words that Ollama knows. It ignores others without saying so.
pub(super) fn for_ollama(mut body: Map<String, Value>) -> Map<String, Value> {
    let template = body.remove("chat_template_kwargs");
    let off = template.is_some_and(|template| template["enable_thinking"] == false);
    if body.remove("no_think").is_some_and(|no| no == true) || off {
        body.insert("reasoning_effort".into(), "none".into());
    }
    body
}

fn keep(mut all: Map<String, Value>, names: &[&str]) -> Map<String, Value> {
    all.retain(|name, _| names.contains(&name.as_str()));
    all
}

fn is_text(content: &Value) -> bool {
    match content {
        Value::Null | Value::String(_) => true,
        Value::Array(parts) => parts.iter().all(|part| {
            let known = |part: &Map<String, Value>| part.keys().all(|key| key == "type" || key == "text");
            part.as_object().is_some_and(known) && part["type"] == "text" && part["text"].is_string()
        }),
        _ => false,
    }
}

/// Whether something in it must stay on this computer.
pub(super) fn has_secret(settings: &Settings, body: &Map<String, Value>) -> bool {
    let bad = |text: &str| {
        !scan_code(text, &settings.allowed).is_empty() || settings.private_words.find(text).is_some()
    };
    // The model's name is the owner's, and was already sent by them.
    let mut rest: Vec<&Value> = body
        .iter()
        .filter(|(key, _)| *key != "model")
        .map(|(_, value)| value)
        .collect();
    while let Some(value) = rest.pop() {
        match value {
            Value::String(text) if bad(text) => return true,
            Value::Array(all) => rest.extend(all),
            Value::Object(all) => {
                if all.keys().any(|key| bad(key)) {
                    return true;
                }
                // `{"password": "…"}`, or a private word in two parts, is only recognised together.
                let pair = |(key, value): (&String, &Value)| {
                    value.as_str().is_some_and(|text| {
                        is_named_secret(key, text, &settings.allowed)
                            || settings.private_words.find(&format!("{key} {text}")).is_some()
                    })
                };
                if all.iter().any(pair) {
                    return true;
                }
                rest.extend(all.values());
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn only_known_fields_and_text_go_on() {
        let kept = clean(map(json!({
            "model": "m", "stream": true, "user": "me", "metadata": {"path": "/home/me"}, "tools": [],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}], "path": "/home/me"},
                {"role": "assistant", "content": null, "tool_calls": []}],
        })))
        .unwrap();
        let expected = json!({
            "model": "m", "stream": true, "tools": [],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]},
                {"role": "assistant", "content": null, "tool_calls": []}],
        });
        assert_eq!(Value::Object(kept), expected);

        let image = json!([{"type": "image_url", "image_url": {"url": "http://192.168.0.1/"}}]);
        let hidden = json!([{"type": "text", "text": "hi", "image_url": "http://192.168.0.1/"}]);
        for bad in [
            json!({"model": "m", "messages": [{"role": "user", "content": image}]}),
            json!({"model": "m", "messages": [{"role": "user", "content": hidden}]}),
            json!({"model": "m", "messages": [{"content": "hi"}]}),
            json!({"model": "m", "messages": ["hi"]}),
            json!({"model": "m", "messages": []}),
            json!({"model": "m"}),
            json!({"messages": [{"role": "user", "content": "hi"}]}),
            json!({"model": 1, "messages": [{"role": "user", "content": "hi"}]}),
            json!({"model": "m", "stream": "yes", "messages": [{"role": "user", "content": "hi"}]}),
        ] {
            assert_eq!(clean(map(bad.clone())), Err(Refusal::NotSupported), "{bad}");
        }
    }

    #[test]
    fn secrets_are_found_anywhere_in_a_request() {
        let mut settings = Settings::new("Alex").unwrap();
        settings.private_words.add("Acme Client").unwrap();
        // Put together here, so that no scanner takes this file for a leak.
        let key = format!("AKIA{}", "ABCDEFGHIJKLMNOP");
        let say = |text: &str| json!({"messages": [{"role": "user", "content": text}]});
        assert!(!has_secret(
            &settings,
            &map(say("let token = next_token(input)?;"))
        ));
        for bad in [
            say(&format!("line\n{key}")),
            say("for acme-client"),
            json!({"tools": [{"function": {"description": key}}]}),
            json!({"messages": [{"tool_calls": [{"function": {"arguments": format!("{{\"a\":\"{key}\"}}")}}]}]}),
            json!({"chat_template_kwargs": {"password": "swordfish"}}),
            json!({"stop": [key]}),
        ] {
            assert!(has_secret(&settings, &map(bad.clone())), "{bad}");
        }
    }

    #[test]
    fn ollama_is_told_not_to_think_in_its_own_words() {
        let sent = |extra: Value| {
            let mut body = map(json!({"model": "m", "seed": 1}));
            body.extend(map(extra));
            Value::Object(for_ollama(body))
        };
        let plain = json!({"model": "m", "seed": 1});
        let off = json!({"model": "m", "seed": 1, "reasoning_effort": "none"});
        assert_eq!(sent(json!({"no_think": true})), off);
        assert_eq!(
            sent(json!({"chat_template_kwargs": {"enable_thinking": false}})),
            off
        );
        assert_eq!(
            sent(json!({"no_think": false, "chat_template_kwargs": {"x": 1}})),
            plain
        );
    }

    #[test]
    fn a_line_break_does_not_make_a_secret() {
        let settings = Settings::new("Alex").unwrap();
        for fine in [
            json!({"role": "user", "content": "It is shown until the token is reset.\n2. Next step."}),
            json!({"password": ""}),
            json!({"password": "<your password>"}),
        ] {
            let body = json!({"messages": [fine]});
            assert!(!has_secret(&settings, &map(body.clone())), "{body}");
        }
    }

    #[test]
    fn a_name_can_make_its_value_a_secret() {
        let mut settings = Settings::new("Alex").unwrap();
        settings.private_words.add("Acme Client").unwrap();
        for bad in [
            json!({"password": "swordfish"}),
            json!({"password": "sw\"ordfish"}),
            json!({"password": "\"swordfish\""}),
            json!({"password": "sword\nfish"}),
            json!({"password": "sw\nord\"fi\\sh"}),
            json!({"password": "sword\\fish"}),
            json!({"DB_PASSWORD": "it's a fish"}),
            json!({"acme": "client list"}),
        ] {
            let body = json!({"tools": [bad]});
            assert!(has_secret(&settings, &map(body.clone())), "{body}");
        }
    }
}
