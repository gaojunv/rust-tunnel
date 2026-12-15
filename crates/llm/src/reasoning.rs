//! 请求侧 `reasoning_content` 规范化。
//!
//! 部分客户端（如 WorkBuddy）在 OpenAI `/v1/chat/completions` 的历史 assistant
//! 消息里用非标准字段 `reasoning` 携带思考内容，而上游 DeepSeek 类思考模式
//! 要求历史 assistant 消息必须带 `reasoning_content`，否则返回 400
//! 「The reasoning_content in the thinking mode must be passed back to the API.」。
//!
//! 本模块只做请求体归一化：把 `reasoning` 复制到 `reasoning_content`，并在
//! 已知需要该字段的上游（或会话本身已出现思考字段）时为空缺的 assistant
//! 消息补 `""` 占位。

use serde_json::Value;

/// 模型名关键字：命中即视为要求思考历史携带 `reasoning_content` 的上游。
const REASONING_MODEL_KEYWORDS: &[&str] = &["deepseek", "kimi", "moonshot", "mimo", "glm", "zhipu"];

/// 判断上游模型名是否属于要求历史 assistant 消息携带 `reasoning_content` 的系列。
///
/// 匹配小写化后的模型名是否包含 `deepseek` / `kimi` / `moonshot` / `mimo` /
/// `glm` / `zhipu` 任一关键字。
#[must_use]
pub fn model_requires_reasoning_content(model_hint: &str) -> bool {
    let lower = model_hint.to_ascii_lowercase();
    REASONING_MODEL_KEYWORDS
        .iter()
        .any(|keyword| lower.contains(keyword))
}

/// 规范化 `body["messages"]` 中历史 assistant 消息的 `reasoning_content`。
///
/// 仅处理 `role == "assistant"` 的对象，其他角色原样保留：
/// - 若 `reasoning_content` 缺失 / 非字符串 / 空字符串，且 `reasoning` 是非空
///   字符串 → 写入 `reasoning_content = reasoning`（保留原 `reasoning`）。
/// - 否则若 `reasoning_content` 缺失或为 `null`、且本会话已出现思考字段
///   （任一 assistant 消息带非空 `reasoning_content` 或 `reasoning`），或
///   `model_hint` 命中 [`model_requires_reasoning_content`] → 补 `""` 占位。
///
/// 返回是否发生了任何修改。
pub fn backfill_reasoning_content(body: &mut Value, model_hint: &str) -> bool {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };

    let has_reasoning_signal = messages.iter().any(|msg| {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            return false;
        }
        ["reasoning_content", "reasoning"].iter().any(|field| {
            msg.get(*field)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        })
    });
    let placeholder_allowed = has_reasoning_signal || model_requires_reasoning_content(model_hint);

    let mut changed = false;
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        let rc_non_empty = obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if rc_non_empty {
            continue;
        }

        let reasoning = obj
            .get("reasoning")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(reasoning) = reasoning {
            obj.insert("reasoning_content".into(), Value::String(reasoning));
            changed = true;
        } else if placeholder_allowed
            && matches!(obj.get("reasoning_content"), None | Some(Value::Null))
        {
            obj.insert("reasoning_content".into(), Value::String(String::new()));
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn copies_reasoning_to_reasoning_content_and_keeps_original() {
        let mut body = json!({
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
                {
                    "role": "assistant",
                    "content": "hello",
                    "reasoning": "thought"
                },
                {"role": "tool", "content": "result", "tool_call_id": "1"}
            ]
        });
        assert!(!model_requires_reasoning_content("gpt-4o"));
        assert!(backfill_reasoning_content(&mut body, "gpt-4o"));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["reasoning_content"], "thought");
        assert_eq!(msgs[2]["reasoning"], "thought");
        assert!(msgs[0].get("reasoning_content").is_none());
        assert!(msgs[1].get("reasoning_content").is_none());
        assert!(msgs[3].get("reasoning_content").is_none());
    }

    #[test]
    fn keeps_existing_non_empty_reasoning_content() {
        let mut body = json!({
            "messages": [{
                "role": "assistant",
                "content": "answer",
                "reasoning": "new",
                "reasoning_content": "original"
            }]
        });
        assert!(!backfill_reasoning_content(&mut body, "deepseek-chat"));
        assert_eq!(body["messages"][0]["reasoning_content"], "original");
    }

    #[test]
    fn placeholder_filled_when_other_assistant_has_reasoning() {
        let mut body = json!({
            "messages": [
                {"role": "assistant", "content": "a", "reasoning": "thought"},
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": "b"}
            ]
        });
        assert!(backfill_reasoning_content(&mut body, "gpt-4o"));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["reasoning_content"], "thought");
        assert_eq!(msgs[2]["reasoning_content"], "");
    }

    #[test]
    fn deepseek_model_fills_placeholder_without_signal() {
        let mut body = json!({
            "messages": [
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": "a"}
            ]
        });
        assert!(model_requires_reasoning_content("DeepSeek-V4.1-Flash"));
        assert!(backfill_reasoning_content(&mut body, "deepseek-v4.1-flash"));
        assert_eq!(body["messages"][1]["reasoning_content"], "");
        assert_eq!(body["messages"][0].get("reasoning_content"), None);
    }

    #[test]
    fn non_reasoning_model_left_untouched() {
        let mut body = json!({
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "q"},
                {"role": "assistant", "content": "a"}
            ]
        });
        let before = body.clone();
        assert!(!backfill_reasoning_content(&mut body, "gpt-4o"));
        assert_eq!(body, before);
    }

    #[test]
    fn model_keywords_match_case_insensitively() {
        for model in [
            "deepseek-chat",
            "Kimi-K2",
            "moonshot-v1",
            "MiMo-7B",
            "glm-4.6",
            "zhipu/glm",
        ] {
            assert!(model_requires_reasoning_content(model), "{model}");
        }
        assert!(!model_requires_reasoning_content("claude-sonnet"));
        assert!(!model_requires_reasoning_content("gpt-4o"));
    }
}
