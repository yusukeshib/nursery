//! The status line of pi's interactive footer, from what pi answers over
//! RPC: `↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 (sub) 54.6%/1.0M (auto)`
//! and `claude-opus-5-5 • high`.
//!
//! pi (1.9.0, `modes/interactive/components/footer.js`) builds it from
//! - the session's usage totals: input, output, cache read and cache write
//!   tokens and the cost (`get_session_stats` `tokens` / `cost`, which add up
//!   the same entries the footer does);
//! - the cache hit rate of the latest assistant message: cache read /
//!   (input + cache read + cache write) of its `usage`;
//! - the context usage (`get_session_stats` `contextUsage`: percent, or
//!   `?` right after a compaction, and the window, else the model's);
//! - the model id and, for reasoning models, the thinking level
//!   (`get_state`), and ` (auto)` while auto-compaction is on.
//!
//! Every number is formatted as pi formats it ([`format_tokens`], one
//! decimal for percentages, three for the cost). pi adds ` (sub)` to the
//! cost while the model's provider is used through a subscription, which
//! RPC does not tell (pi's `isUsingSubscription` reads its auth store); so
//! nursery adds it only where pi decides it without the auth store: the
//! `kimi-coding` provider.

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

/// A token count as pi's footer shows it: `999`, `1.2k`, `945k`, `2.6M`,
/// `645M`.
pub fn format_tokens(count: u64) -> String {
    let n = count as f64;
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        format!("{}k", js_fixed(n / 1_000.0, 1))
    } else if count < 1_000_000 {
        format!("{}k", js_round(n / 1_000.0))
    } else if count < 10_000_000 {
        format!("{}M", js_fixed(n / 1_000_000.0, 1))
    } else {
        format!("{}M", js_round(n / 1_000_000.0))
    }
}

/// JavaScript's `Math.round` (halves round up).
fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// JavaScript's `Number.prototype.toFixed` for the values here: halves
/// round up (Rust's formatting rounds them to even).
fn js_fixed(x: f64, digits: usize) -> String {
    let m = 10f64.powi(digits as i32);
    let r = (x * m).round() / m;
    format!("{r:.digits$}")
}

fn num(v: Option<&Value>) -> u64 {
    v.and_then(|v| v.as_f64()).map_or(0, |f| f.max(0.0) as u64)
}

/// The cache hit rate in percent of an assistant message's `usage`, when it
/// had prompt tokens.
pub fn cache_hit_rate(usage: &Value) -> Option<f64> {
    let get = |k: &str| usage.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let prompt = get("input") + get("cacheRead") + get("cacheWrite");
    (prompt > 0.0).then(|| get("cacheRead") / prompt * 100.0)
}

/// pi's footer status line, from pi's `get_session_stats` and `get_state`
/// (asked when a deck session opens and after each assistant message and
/// run; read-only sessions show what their output holds), formatted as
/// pi formats it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct StatsData {
    /// pi has answered `get_session_stats` (else the texts are empty).
    pub available: bool,
    /// `↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 54.6%/1.0M (auto)`:
    /// input, output, cache read and cache write tokens, the latest
    /// message's cache hit rate, the cost, context usage / window.
    pub text: String,
    /// `text` without the context usage (`↑945k ... $246.322`), which pi
    /// colors on its own.
    pub usage_text: String,
    /// The context usage / window (`54.6%/1.0M (auto)`).
    pub context_text: String,
    /// `claude-opus-5-5 • high`: the model id and thinking level.
    pub model_text: String,
    /// `text` and `model_text` on one line.
    pub line: String,
    /// Context usage in percent; null right after a compaction.
    pub context_percent: Option<f64>,
    /// Over 70 % (pi shows it as a warning) / over 90 % (as an error).
    pub context_warning: bool,
    pub context_error: bool,
}

/// `$.current.stats`: the footer's parts and texts. `stats`: the data of
/// the last `get_session_stats` response; `state`: of the last `get_state`;
/// `usage`: the latest assistant message's usage. Without `stats` it is not
/// `available` (and the texts are empty).
pub fn data(stats: Option<&Value>, state: Option<&Value>, usage: Option<&Value>) -> StatsData {
    let Some(stats) = stats else {
        return StatsData::default();
    };
    let tokens = stats.get("tokens");
    let t = |k: &str| num(tokens.and_then(|t| t.get(k)));
    let (input, output, cache_read, cache_write) =
        (t("input"), t("output"), t("cacheRead"), t("cacheWrite"));
    let cost = stats.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
    let model = state.and_then(|s| s.get("model")).filter(|m| m.is_object());
    let provider = model
        .and_then(|m| m.get("provider"))
        .and_then(Value::as_str);
    let subscription = provider == Some("kimi-coding");
    let hit = usage.and_then(cache_hit_rate);

    let mut parts = Vec::new();
    if input > 0 {
        parts.push(format!("↑{}", format_tokens(input)));
    }
    if output > 0 {
        parts.push(format!("↓{}", format_tokens(output)));
    }
    if cache_read > 0 {
        parts.push(format!("R{}", format_tokens(cache_read)));
    }
    if cache_write > 0 {
        parts.push(format!("W{}", format_tokens(cache_write)));
    }
    if (cache_read > 0 || cache_write > 0)
        && let Some(h) = hit
    {
        parts.push(format!("CH{}%", js_fixed(h, 1)));
    }
    if cost != 0.0 || subscription {
        let sub = if subscription { " (sub)" } else { "" };
        parts.push(format!("${}{sub}", js_fixed(cost, 3)));
    }
    let context = stats.get("contextUsage").filter(|c| c.is_object());
    let window = context
        .and_then(|c| c.get("contextWindow"))
        .and_then(Value::as_f64)
        .or_else(|| {
            model
                .and_then(|m| m.get("contextWindow"))
                .and_then(Value::as_f64)
        })
        .map_or(0, |w| w.max(0.0) as u64);
    // No context usage at all: 0 (pi's default); a null percent (just
    // after a compaction): unknown.
    let percent = match context.map(|c| c.get("percent")) {
        Some(Some(Value::Null)) => None,
        Some(Some(p)) => Some(p.as_f64().unwrap_or(0.0)),
        _ => Some(0.0),
    };
    let auto = state
        .and_then(|s| s.get("autoCompactionEnabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let auto = if auto { " (auto)" } else { "" };
    let usage_text = parts.join(" ");
    let context_text = match percent {
        Some(p) => format!("{}%/{}{auto}", js_fixed(p, 1), format_tokens(window)),
        None => format!("?/{}{auto}", format_tokens(window)),
    };
    parts.push(context_text.clone());

    let model_id = model
        .and_then(|m| m.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("no-model");
    let reasoning = model
        .and_then(|m| m.get("reasoning"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let thinking = state
        .and_then(|s| s.get("thinkingLevel"))
        .and_then(Value::as_str)
        .unwrap_or("off");
    let model_text = if !reasoning {
        model_id.to_owned()
    } else if thinking == "off" {
        format!("{model_id} • thinking off")
    } else {
        format!("{model_id} • {thinking}")
    };
    let text = parts.join(" ");
    let p = percent.unwrap_or(0.0);
    StatsData {
        available: true,
        line: format!("{text}  {model_text}"),
        text,
        usage_text,
        context_text,
        model_text,
        context_percent: percent,
        context_warning: p > 70.0 && p <= 90.0,
        context_error: p > 90.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(stats: Option<&Value>, state: Option<&Value>, usage: Option<&Value>) -> Value {
        serde_json::to_value(data(stats, state, usage)).unwrap()
    }

    #[test]
    fn tokens_like_pi() {
        let cases = [
            (0, "0"),
            (999, "999"),
            (1_000, "1.0k"),
            (1_250, "1.3k"),
            (9_999, "10.0k"),
            (10_000, "10k"),
            (945_000, "945k"),
            (999_499, "999k"),
            (999_500, "1000k"),
            (1_000_000, "1.0M"),
            (2_600_000, "2.6M"),
            (7_640_000, "7.6M"),
            (10_000_000, "10M"),
            (645_400_000, "645M"),
            (645_500_000, "646M"),
        ];
        for (n, s) in cases {
            assert_eq!(format_tokens(n), s, "{n}");
        }
    }

    #[test]
    fn cache_hit_of_the_latest_message() {
        let u = json!({"input": 10, "cacheRead": 988, "cacheWrite": 2});
        assert_eq!(format!("{:.1}", cache_hit_rate(&u).unwrap()), "98.8");
        assert_eq!(cache_hit_rate(&json!({"input": 0})), None);
    }

    fn stats() -> Value {
        json!({
            "tokens": {"input": 945_000, "output": 2_600_000, "cacheRead": 645_000_000,
                       "cacheWrite": 7_600_000, "total": 0},
            "cost": 246.3216,
            "contextUsage": {"tokens": 546_000, "contextWindow": 1_000_000, "percent": 54.6},
        })
    }

    fn state(provider: &str, auto: bool) -> Value {
        json!({
            "model": {"id": "claude-opus-5-5", "provider": provider, "reasoning": true,
                      "contextWindow": 200_000},
            "thinkingLevel": "high",
            "autoCompactionEnabled": auto,
        })
    }

    #[test]
    fn the_footer_line() {
        let usage = json!({"input": 10, "output": 5, "cacheRead": 988, "cacheWrite": 2});
        let v = status(
            Some(&stats()),
            Some(&state("anthropic", false)),
            Some(&usage),
        );
        assert_eq!(v["available"], true);
        assert_eq!(
            v["text"],
            "↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 54.6%/1.0M"
        );
        assert_eq!(v["model_text"], "claude-opus-5-5 • high");
        assert_eq!(v["context_warning"], false);
        // Auto-compaction, subscription (kimi-coding only), thinking off.
        let mut st = state("kimi-coding", true);
        st["thinkingLevel"] = json!("off");
        let v = status(Some(&stats()), Some(&st), Some(&usage));
        assert_eq!(
            v["text"],
            "↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 (sub) 54.6%/1.0M (auto)"
        );
        assert_eq!(v["model_text"], "claude-opus-5-5 • thinking off");
    }

    #[test]
    fn missing_parts_are_left_out() {
        // No usage yet, no cost, context unknown after a compaction, a
        // model without reasoning, the window from the model.
        let s = json!({"tokens": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                       "cost": 0, "contextUsage": {"tokens": null, "contextWindow": 200_000, "percent": null}});
        let st = json!({"model": {"id": "m", "provider": "p", "reasoning": false}});
        let v = status(Some(&s), Some(&st), None);
        assert_eq!(v["text"], "?/200k (auto)");
        assert_eq!(v["model_text"], "m");
        // No context usage at all: 0%, window from the model.
        let s = json!({"tokens": {"input": 5, "output": 0, "cacheRead": 100, "cacheWrite": 0}, "cost": 0.0004});
        let st =
            json!({"model": {"id": "m", "contextWindow": 128_000}, "autoCompactionEnabled": false});
        let v = status(Some(&s), Some(&st), None);
        assert_eq!(v["text"], "↑5 R100 $0.000 0.0%/128k");
        // Nothing from get_session_stats: not shown.
        let v = status(None, Some(&st), None);
        assert_eq!(v["available"], false);
        assert_eq!(v["text"], "");
        // Warning and error levels as pi colors them.
        let s = json!({"contextUsage": {"contextWindow": 100, "percent": 91.0}});
        assert_eq!(status(Some(&s), None, None)["context_error"], true);
        assert_eq!(status(Some(&s), None, None)["model_text"], "no-model");
    }
}
