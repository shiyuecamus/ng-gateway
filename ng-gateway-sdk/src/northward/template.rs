use dashmap::DashMap;
use handlebars::{
    Context as HbContext, Handlebars, Helper, HelperDef, Output, RenderContext, RenderError,
    RenderErrorReason,
};
use once_cell::sync::Lazy;
use serde::Serialize;
use serde_json::Value;
use std::{
    hash::{DefaultHasher, Hasher as _},
    sync::RwLock,
};

/// Stream routing accepts literals and stable identity substitutions only.
/// Time-dependent helpers/fields would move successive states to different logs.
pub fn validate_stream_routing_template(template: &str) -> Result<(), String> {
    let invalid = || {
        "Stream topic/key must be nonempty and use only stable identity substitutions: app_id, app_name, plugin_type, event_kind, device_id, device_name, device_type, channel_name".to_string()
    };
    if template.trim().is_empty() {
        return Err(invalid());
    }
    let mut remaining = template;
    while let Some(start) = remaining.find("{{") {
        if remaining[..start].contains(['{', '}']) {
            return Err(invalid());
        }
        let Some((field, tail)) = remaining[start + 2..].split_once("}}") else {
            return Err(invalid());
        };
        if !matches!(
            field.trim(),
            "app_id"
                | "app_name"
                | "plugin_type"
                | "event_kind"
                | "device_id"
                | "device_name"
                | "device_type"
                | "channel_name"
        ) {
            return Err(invalid());
        }
        remaining = tail;
    }
    if remaining.contains(['{', '}']) {
        return Err(invalid());
    }
    Ok(())
}

/// Render a topic/key template using **Handlebars** syntax.
///
/// Implementation notes:
/// - We cache compiled templates by their original string to avoid recompilation on hot paths.
/// - We keep handlebars **non-strict** to match prior behavior (missing keys -> empty string).
pub fn render_template(template: &str, data: &Value) -> String {
    static HB: Lazy<RwLock<Handlebars<'static>>> = Lazy::new(|| {
        let mut hb = Handlebars::new();
        // Keep missing keys as empty string, consistent with previous behavior.
        hb.set_strict_mode(false);
        // Avoid HTML escaping (topics/keys are plain text)
        hb.register_escape_fn(handlebars::no_escape);
        hb.register_helper("default", Box::new(DefaultHelper));
        RwLock::new(hb)
    });
    static REG: Lazy<DashMap<String, String>> = Lazy::new(DashMap::new); // template -> name

    let name = if let Some(v) = REG.get(template) {
        v.clone()
    } else {
        let processed = template.to_string();
        let key = format!("t_{:x}", hash64(template.as_bytes()));

        // Register only once (best-effort). Never panic on a poisoned lock.
        if let Ok(mut hb) = HB.write() {
            if hb.get_template(&key).is_none() {
                // Best-effort: if registration fails, we fall back to direct render_template below.
                let _ = hb.register_template_string(&key, processed);
            }
        }

        REG.insert(template.to_string(), key.clone());
        key
    };

    // Render with cached template when possible. Never panic on a poisoned lock.
    if let Ok(hb) = HB.read() {
        return hb
            .render(&name, data)
            .or(hb.render_template(template, data))
            .unwrap_or_default();
    }

    // Lock poisoned: degrade gracefully by building a local renderer (no cache).
    let mut hb = Handlebars::new();
    hb.set_strict_mode(false);
    hb.register_escape_fn(handlebars::no_escape);
    hb.register_helper("default", Box::new(DefaultHelper));
    hb.render_template(template, data).unwrap_or_default()
}

/// Render a topic/key template using **Handlebars** syntax from any serde-serializable context.
///
/// # Notes
/// - This avoids forcing callers to allocate a `serde_json::Value` first.
/// - Internally, Handlebars will still build its JSON context, but callers can pass borrowed
///   views to avoid intermediate owned structures.
pub fn render_template_serde<T: Serialize>(template: &str, data: &T) -> String {
    static HB: Lazy<RwLock<Handlebars<'static>>> = Lazy::new(|| {
        let mut hb = Handlebars::new();
        hb.set_strict_mode(false);
        hb.register_escape_fn(handlebars::no_escape);
        hb.register_helper("default", Box::new(DefaultHelper));
        RwLock::new(hb)
    });
    static REG: Lazy<DashMap<String, String>> = Lazy::new(DashMap::new); // template -> name

    let name = if let Some(v) = REG.get(template) {
        v.clone()
    } else {
        let processed = template.to_string();
        let key = format!("t_{:x}", hash64(template.as_bytes()));
        if let Ok(mut hb) = HB.write() {
            if hb.get_template(&key).is_none() {
                let _ = hb.register_template_string(&key, processed);
            }
        }
        REG.insert(template.to_string(), key.clone());
        key
    };

    if let Ok(hb) = HB.read() {
        return hb
            .render(&name, data)
            .or(hb.render_template(template, data))
            .unwrap_or_default();
    }

    // Lock poisoned: degrade gracefully by building a local renderer (no cache).
    let mut hb = Handlebars::new();
    hb.set_strict_mode(false);
    hb.register_escape_fn(handlebars::no_escape);
    hb.register_helper("default", Box::new(DefaultHelper));
    hb.render_template(template, data).unwrap_or_default()
}

/// Stable, non-cryptographic hash for cache keys.
fn hash64(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

/// `{{default value "fallback"}}` helper.
#[derive(Clone, Copy)]
struct DefaultHelper;

impl HelperDef for DefaultHelper {
    fn call<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        _r: &'reg Handlebars<'reg>,
        _ctx: &'rc HbContext,
        _rc: &mut RenderContext<'reg, 'rc>,
        out: &mut dyn Output,
    ) -> Result<(), RenderError> {
        let v0 = h.param(0).map(|p| p.value());
        let v1 = h.param(1).map(|p| p.value());

        let selected = match v0 {
            None | Some(Value::Null) => v1,
            Some(Value::String(s)) if s.is_empty() => v1,
            _ => v0,
        };

        match selected {
            Some(v) => {
                write!(out, "{}", handlebars::JsonRender::render(v)).map_err(RenderError::from)
            }
            None => Err(RenderErrorReason::Other("default helper requires 2 params".into()).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn render_basic() {
        let data = json!({"a": "1"});
        assert_eq!(render_template("x.{{a}}.y", &data), "x.1.y");
    }

    #[test]
    fn render_default() {
        let data = json!({});
        assert_eq!(
            render_template("x.{{default missing \"d\"}}.y", &data),
            "x.d.y"
        );
    }
}
