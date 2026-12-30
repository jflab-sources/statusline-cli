// Встроенный источник `"builtin": "cache"` — кэш промпта из JSON сессии (как сегмент
// context-cache старого хоста). Считается в момент запроса, процессов нет. data:
//
//   { "read": 75000, "write": 360, "ratio": 99,         прочитано / записано в кэш,
//     "ttl": "1h", "left": 2520, "share": 0.7 }         доля чтения в последнем запросе;
//                                                       TTL, секунд до остывания, доля TTL
//   { "compacted": true }                               после /compact: current_usage пуст,
//                                                       а кэш в сессии уже был
//
// read/write — только ненулевые; ttl/left/share — если известно время остывания.
// Ни чтения, ни записи — пусто.

use serde_json::{Map, Value, json};

fn num(v: Option<&Value>) -> f64 {
    let n = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    n.filter(|n| n.is_finite()).unwrap_or(0.0)
}

fn ttl_secs(ttl: &str) -> Option<f64> {
    match ttl {
        "5m" => Some(300.0),
        "1h" => Some(3600.0),
        _ => None,
    }
}

pub fn data(root: &Value, now: f64) -> Option<Value> {
    if let Some(precomputed) = root.get("cache").filter(|v| v.is_object()) {
        return Some(precomputed.clone());
    }
    let usage = root.pointer("/context_window/current_usage").filter(|u| !u.is_null());
    let pc = root.get("prompt_cache");
    let field = |k: &str| num(usage.and_then(|u| u.get(k)));
    let (read, write, fresh) = (field("cache_read_input_tokens"), field("cache_creation_input_tokens"), field("input_tokens"));

    if read == 0.0 && write == 0.0 {
        let observed = pc.and_then(|p| p.get("caching_observed")).is_some_and(|c| !matches!(c, Value::Null | Value::Bool(false)));
        return (usage.is_none() && observed).then(|| json!({ "compacted": true }));
    }

    let mut out = Map::new();
    if read > 0.0 {
        out.insert("read".into(), json!(read));
    }
    if write > 0.0 {
        out.insert("write".into(), json!(write));
    }
    let ratio = if read > 0.0 { (read / (read + write + fresh) * 100.0 + 0.5).floor() } else { 0.0 };
    out.insert("ratio".into(), json!(ratio));

    let ttl = pc.and_then(|p| p.get("ttl")).and_then(Value::as_str).filter(|t| ttl_secs(t).is_some());
    let expires = num(pc.and_then(|p| p.get("expires_at")));
    if let Some(ttl) = ttl.filter(|_| expires > 0.0) {
        let left = expires - now;
        let share = if left > 0.0 { left / ttl_secs(ttl).expect("ttl") } else { 0.0 };
        out.insert("ttl".into(), json!(ttl));
        out.insert("left".into(), json!(left));
        out.insert("share".into(), json!(share));
    }
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(read: u64, write: u64, fresh: u64) -> Value {
        json!({ "context_window": { "current_usage": {
            "cache_read_input_tokens": read, "cache_creation_input_tokens": write, "input_tokens": fresh
        } } })
    }

    #[test]
    fn ratio_and_tokens() {
        assert_eq!(data(&usage(75_000, 360, 640), 0.0), Some(json!({ "read": 75000.0, "write": 360.0, "ratio": 99.0 })));
        assert_eq!(data(&usage(0, 5000, 10), 0.0), Some(json!({ "write": 5000.0, "ratio": 0.0 })));
        assert_eq!(data(&usage(0, 0, 10), 0.0), None);
    }

    #[test]
    fn ttl_countdown() {
        let mut v = usage(1000, 0, 0);
        v["prompt_cache"] = json!({ "ttl": "5m", "expires_at": 1150 });
        let d = data(&v, 1000.0).unwrap();
        assert_eq!((d["ttl"].as_str(), d["left"].as_f64(), d["share"].as_f64()), (Some("5m"), Some(150.0), Some(0.5)));
        v["prompt_cache"] = json!({ "ttl": "5m", "expires_at": 900 });
        assert_eq!(data(&v, 1000.0).unwrap()["share"], 0.0);
        v["prompt_cache"] = json!({ "ttl": "2h", "expires_at": 1150 });
        assert!(data(&v, 1000.0).unwrap().get("ttl").is_none(), "неизвестный TTL — без таймера");
    }

    #[test]
    fn after_compact() {
        let v = json!({ "context_window": {}, "prompt_cache": { "caching_observed": true } });
        assert_eq!(data(&v, 0.0), Some(json!({ "compacted": true })));
        assert_eq!(data(&json!({ "prompt_cache": { "caching_observed": false } }), 0.0), None);
    }
}
