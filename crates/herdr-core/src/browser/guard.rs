//! What a client may ask a shared browser. Sessions alone do not keep
//! clients apart: a browser-wide call (`Browser.*`, `Storage.*`, a new
//! browser context, auto-attaching from the browser target) reaches every
//! client's pages. Only these domains pass, and from `Target` and `Browser`
//! only the calls that stay inside what the client can see; target ids are
//! then checked against ownership by the mux.

/// Domains a page needs, all scoped to a session the client holds.
const DOMAINS: &[&str] = &[
    "Accessibility",
    "Animation",
    "Audits",
    "CSS",
    "DOM",
    "DOMDebugger",
    "DOMSnapshot",
    "Debugger",
    "Emulation",
    "Fetch",
    "HeapProfiler",
    "IO",
    "Input",
    "Inspector",
    "LayerTree",
    "Log",
    "Network",
    "Overlay",
    "Page",
    "Performance",
    "PerformanceTimeline",
    "Profiler",
    "Runtime",
    "Security",
];

/// `Target` calls that name a target the client must be able to see.
pub const ON_A_TARGET: &[&str] = &[
    "Target.attachToTarget",
    "Target.activateTarget",
    "Target.closeTarget",
    "Target.getTargetInfo",
    "Browser.getWindowForTarget",
];

/// Whether `method` may go to the browser; why not, if it may not.
/// `on_root` is a call on the client's own browser session (no page).
pub fn permitted(method: &str, params: &serde_json::Value, on_root: bool) -> Result<(), &'static str> {
    let (domain, _) = method.split_once('.').unwrap_or((method, ""));
    match method {
        "Browser.getVersion" | "Target.getTargets" | "Target.setDiscoverTargets" | "Target.detachFromTarget" => Ok(()),
        "Target.createTarget" if params.get("browserContextId").is_some() => Err("a target in another browser context"),
        "Target.createTarget" => Ok(()),
        "Target.setAutoAttach" if on_root => Err("auto-attach from the browser session reaches every client's pages"),
        "Target.setAutoAttach" => Ok(()),
        m if ON_A_TARGET.contains(&m) && params["targetId"].is_string() => Ok(()),
        _ if DOMAINS.contains(&domain) => Ok(()),
        _ => Err("not allowed through hc: it reaches beyond this client's pages"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn browser_wide_calls_are_refused_and_page_calls_pass() {
        let none = json!({});
        for refused in [
            "Browser.close",
            "Browser.setDownloadBehavior",
            "Storage.getCookies",
            "Storage.clearDataForOrigin",
            "SystemInfo.getInfo",
            "Target.attachToBrowserTarget",
            "Target.createBrowserContext",
            "Target.getBrowserContexts",
            "Target.exposeDevToolsProtocol",
            "Tethering.bind",
        ] {
            assert!(permitted(refused, &none, true).is_err(), "{refused} passed");
        }
        assert!(permitted("Target.setAutoAttach", &none, true).is_err());
        assert!(permitted("Target.setAutoAttach", &none, false).is_ok(), "a page's own frames");
        assert!(
            permitted("Target.createTarget", &json!({"url": "about:blank", "browserContextId": "X"}), true).is_err()
        );
        for passed in ["Page.navigate", "Runtime.evaluate", "Input.dispatchMouseEvent", "Browser.getVersion"] {
            assert!(permitted(passed, &none, false).is_ok(), "{passed} refused");
        }
        assert!(permitted("Target.attachToTarget", &none, true).is_err(), "a target must be named");
    }
}
