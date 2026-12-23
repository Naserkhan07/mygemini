//! Between the OpenAI format and the single text the Gemini website takes:
//! a whole conversation with tools goes in as one prompt, and calls written
//! into the answer come out as real tool calls.

use serde::Deserialize;
use serde_json::{json, Value};

/// Starts a tool call in an answer. Unlikely in ordinary text, and without
/// characters that Markdown changes.
const CALL: &str = "@@CALL";

#[derive(Deserialize)]
pub struct ChatRequest {
    #[serde(default = "default_model")]
    pub model: String,
    pub messages: Vec<Value>,
    #[serde(default)]
    pub tools: Vec<Value>,
    #[serde(default)]
    pub tool_choice: Value,
    #[serde(default)]
    pub stream: bool,
}

fn default_model() -> String {
    "my-gemini-model".to_string()
}

/// The words of a message, whose content is a text or a list of parts.
fn words(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part["type"].as_str() {
                Some("image_url") => "[a picture, which you cannot see here]",
                _ => part["text"].as_str().unwrap_or_default(),
            })
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

impl ChatRequest {
    /// The tools that may be called in this answer.
    pub fn offered(&self) -> &[Value] {
        if self.tool_choice == "none" { &[] } else { &self.tools }
    }

    /// Everything in one text, or nothing if there is nothing to answer.
    pub fn prompt(&self) -> Option<String> {
        let role = |m: &Value| m["role"].as_str().unwrap_or("user").to_string();
        let is_system = |m: &Value| matches!(role(m).as_str(), "system" | "developer");
        let said: Vec<&Value> = self.messages.iter().filter(|m| !is_system(m)).collect();
        let last = said.last()?;
        // One plain question goes in as it is.
        if self.messages.len() == 1 && self.offered().is_empty() {
            return Some(words(&last["content"])).filter(|text| !text.trim().is_empty());
        }

        let mut prompt = String::new();
        let system: Vec<String> = self.messages.iter().filter(|m| is_system(m)).map(|m| words(&m["content"])).collect();
        if !system.is_empty() {
            prompt.push_str(&format!("# Instructions\n{}\n\n", system.join("\n\n")));
        }
        if !self.offered().is_empty() {
            // Asked plainly, Gemini talks about its own abilities instead.
            prompt.push_str(
                "# Your task\nYou write the next answer of the assistant in the conversation below. The assistant is \
                 part of a program on the user's PC. The program reads the answer and really carries out the \
                 commands in it, so the assistant can do everything its commands can. This is not about your own \
                 abilities or about tools of this website: you only write text.\n\n\
                 # Commands\nEach has a name, a description and a JSON schema of its arguments:\n",
            );
            for tool in self.offered() {
                prompt.push_str(&format!("{}\n", tool["function"]));
            }
            prompt.push_str(&format!(
                "\nTo run commands, end the answer with one line like this and write nothing after it:\n\
                 {CALL} [{{\"name\": \"command_name\", \"arguments\": {{\"key\": \"value\"}}}}]\n\
                 It is valid JSON on one line, not in a code block. Several commands go into the same list. \
                 Their results come in the next message; never invent one. If no command is needed, \
                 the answer is just text.\n\n"
            ));
            if self.tool_choice == "required" || self.tool_choice.is_object() {
                prompt.push_str("This time the answer must run a command.\n\n");
            }
        }
        prompt.push_str("# Conversation\n");
        for message in &said {
            let text = words(&message["content"]);
            match role(message).as_str() {
                "assistant" => {
                    prompt.push_str(&format!("Assistant: {text}\n"));
                    let calls: Vec<Value> = message["tool_calls"].as_array().into_iter().flatten()
                        .map(|call| {
                            let arguments = call["function"]["arguments"].as_str().unwrap_or("{}");
                            json!({"name": call["function"]["name"],
                                   "arguments": serde_json::from_str::<Value>(arguments).unwrap_or_else(|_| json!({}))})
                        })
                        .collect();
                    if !calls.is_empty() {
                        prompt.push_str(&format!("{CALL} {}\n", json!(calls)));
                    }
                }
                "tool" => prompt.push_str(&format!("Result of {}: {text}\n", self.called(message))),
                _ => prompt.push_str(&format!("User: {text}\n")),
            }
            prompt.push('\n');
        }
        if !self.offered().is_empty() {
            prompt.push_str(&format!(
                "If the user wants something done that a command above can do, the answer runs it with a {CALL} line. \
                 It never says that this is impossible and never tells the user to do it.\n"
            ));
        }
        prompt.push_str("Write only the assistant's next answer, without \"Assistant:\" in front.");
        Some(prompt)
    }

    /// The name of the tool a result belongs to.
    fn called(&self, result: &Value) -> String {
        self.messages.iter()
            .filter_map(|m| m["tool_calls"].as_array()).flatten()
            .find(|call| call["id"] == result["tool_call_id"])
            .and_then(|call| call["function"]["name"].as_str())
            .or_else(|| result["name"].as_str())
            .unwrap_or("the tool")
            .to_string()
    }
}

/// Marks the website puts into answers for its own cards. They lead nowhere.
const MARK: &str = "http://googleusercontent.com/";

/// The answer without those marks, nor one that is still being written.
pub fn without_marks(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        clean.push_str(&rest[..at]);
        let end = rest[at..].find(char::is_whitespace).map_or(rest.len(), |n| at + n);
        rest = &rest[end..];
    }
    clean.push_str(rest);
    let word = clean.rfind(char::is_whitespace).map_or(0, |at| at + clean[at..].chars().next().map_or(1, char::len_utf8));
    if clean.len() >= word + 4 && MARK.starts_with(&clean[word..]) {
        clean.truncate(word);
    }
    clean
}

/// How much of a growing answer is surely ordinary text and can be passed on.
pub fn settled(text: &str, tools: bool) -> &str {
    if !tools {
        return text;
    }
    // A call may be on its way, perhaps wrapped in a code block.
    if text.trim_start().starts_with(['@', '`']) {
        return "";
    }
    let text = text.split("@@").next().unwrap_or_default();
    text.trim_end_matches(|c: char| c.is_whitespace() || "@`".contains(c))
}

/// Splits a finished answer into its text and its tool calls. A call that
/// cannot be read is an error, not something to show the user.
pub fn split(answer: &str, tools: &[Value]) -> Result<(String, Vec<Value>), String> {
    let Some(at) = answer.find(CALL).filter(|_| !tools.is_empty()) else {
        return Ok((answer.trim().to_string(), Vec::new()));
    };
    let mut calls = Vec::new();
    for written in answer[at..].split(CALL).skip(1) {
        let start = written.find(['[', '{']).ok_or("a tool call without arguments")?;
        let value = serde_json::Deserializer::from_str(&written[start..]).into_iter::<Value>().next()
            .and_then(Result::ok).ok_or("a tool call that is not valid JSON")?;
        for call in if let Value::Array(list) = value { list } else { vec![value] } {
            let name = call["name"].as_str().unwrap_or_default();
            if !tools.iter().any(|t| t["function"]["name"] == name) {
                return Err(format!("a call to an unknown tool '{name}'"));
            }
            let arguments = match &call["arguments"] {
                Value::String(text) => text.clone(),
                Value::Null => "{}".to_string(),
                other => other.to_string(),
            };
            calls.push(json!({"name": name, "arguments": arguments}));
        }
    }
    if calls.is_empty() {
        return Err("an empty list of tool calls".into());
    }
    Ok((settled(answer, true).trim().to_string(), calls))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body: Value) -> ChatRequest {
        serde_json::from_value(body).unwrap()
    }

    fn tools() -> Value {
        json!([{"type": "function", "function": {"name": "open_app", "parameters": {}}}])
    }

    #[test]
    fn sends_one_plain_question_as_it_is() {
        let plain = request(json!({"messages": [{"role": "user", "content": "9+99?"}]}));
        assert_eq!(plain.prompt().unwrap(), "9+99?");
        assert!(request(json!({"messages": []})).prompt().is_none());
    }

    #[test]
    fn puts_everything_said_into_the_prompt() {
        let prompt = request(json!({"tools": tools(), "messages": [
            {"role": "system", "content": "Be kind."},
            {"role": "user", "content": [{"type": "text", "text": "Open Paint"}, {"type": "image_url", "image_url": {"url": "x"}}]},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "function": {"name": "open_app", "arguments": "{\"name\":\"Paint\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "opened"}]})).prompt().unwrap();
        for part in ["Be kind.", "User: Open Paint", "cannot see", "@@CALL [{\"arguments\":{\"name\":\"Paint\"},\"name\":\"open_app\"}]", "Result of open_app: opened"] {
            assert!(prompt.contains(part), "{part} is missing in {prompt}");
        }
    }

    #[test]
    fn reads_tool_calls_out_of_an_answer() {
        let offered = tools();
        let offered = offered.as_array().unwrap();
        let read = |text: &str| split(text, offered);
        let call = json!({"name": "open_app", "arguments": "{\"name\":\"Paint\"}"});
        for text in [
            "@@CALL [{\"name\": \"open_app\", \"arguments\": {\"name\":\"Paint\"}}]",
            "```json\n@@CALL {\"name\": \"open_app\", \"arguments\": \"{\\\"name\\\":\\\"Paint\\\"}\"}\n```",
        ] {
            assert_eq!(read(text).unwrap(), (String::new(), vec![call.clone()]), "{text}");
        }
        let (text, calls) = read("Opening it.\n@@CALL [{\"name\": \"open_app\"}]").unwrap();
        assert_eq!((text.as_str(), calls.len()), ("Opening it.", 1));
        assert_eq!(read("Hello").unwrap(), ("Hello".into(), vec![]));
        assert!(read("@@CALL [{\"name\": \"open_app\", ").is_err() && read("@@CALL [{\"name\": \"format_disk\"}]").is_err());
    }

    #[test]
    fn leaves_out_the_marks_of_the_website() {
        assert_eq!(without_marks("Cats purr.\n\nhttp://googleusercontent.com/lmdx_content/Ab1\nYes"), "Cats purr.\n\n\nYes");
        assert_eq!(without_marks("नमस्ते http://google"), "नमस्ते ");
        assert_eq!(without_marks("See http://example.com/a"), "See http://example.com/a");
        assert_eq!(without_marks("oh"), "oh");
    }

    #[test]
    fn holds_back_what_may_become_a_call() {
        assert_eq!(settled("Opening it.\n@", true), "Opening it.");
        assert_eq!(settled("Opening it.\n@@CALL [", true), "Opening it.");
        assert_eq!(settled("```\n@@CA", true), "");
        assert_eq!(settled("mail me @", false), "mail me @");
    }
}
