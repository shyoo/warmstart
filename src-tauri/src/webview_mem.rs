//! Windows WebView2 memory target level and tray suspend/resume helpers.
//!
//! No-ops on non-Windows platforms. All COM errors are ignored gracefully so older
//! WebView2 runtimes without `ICoreWebView2_19` or `ICoreWebView2_3` continue working.

use tauri::WebviewWindow;

/// Desired WebView2 memory usage hint for the main window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryTarget {
    Normal,
    Low,
}

impl MemoryTarget {
    /// Returns `true` when the target asks WebView2 to release idle memory.
    pub fn is_low(self) -> bool {
        matches!(self, Self::Low)
    }
}

/// Hint WebView2 to use normal or low memory for `window`.
pub fn set_memory_target(window: &WebviewWindow, target: MemoryTarget) {
    #[cfg(target_os = "windows")]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
        };
        use windows_core::Interface;

        let level = match target {
            MemoryTarget::Normal => COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
            MemoryTarget::Low => COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        };
        let _ = window.with_webview(move |webview| unsafe {
            let Ok(core) = webview.controller().CoreWebView2() else {
                return;
            };
            if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                let _ = core19.SetMemoryUsageTargetLevel(level);
            }
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (window, target);
    }
}

/// Ask WebView2 to suspend its renderer/timers when hidden to tray.
pub fn try_suspend(window: &WebviewWindow) {
    #[cfg(target_os = "windows")]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
        use webview2_com::TrySuspendCompletedHandler;
        use windows_core::Interface;

        let _ = window.with_webview(|webview| unsafe {
            let Ok(core) = webview.controller().CoreWebView2() else {
                return;
            };
            if let Ok(core3) = core.cast::<ICoreWebView2_3>() {
                let handler = TrySuspendCompletedHandler::create(Box::new(|_res, _ok| Ok(())));
                let _ = core3.TrySuspend(&handler);
            }
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = window;
    }
}

/// Resume a previously suspended WebView2 before showing or focusing `window`.
pub fn resume(window: &WebviewWindow) {
    #[cfg(target_os = "windows")]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_3;
        use windows_core::Interface;

        let _ = window.with_webview(|webview| unsafe {
            let Ok(core) = webview.controller().CoreWebView2() else {
                return;
            };
            if let Ok(core3) = core.cast::<ICoreWebView2_3>() {
                let _ = core3.Resume();
            }
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = window;
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryTarget;

    #[test]
    fn memory_target_reports_low_flag_accurately() {
        assert!(!MemoryTarget::Normal.is_low());
        assert!(MemoryTarget::Low.is_low());
        assert_ne!(MemoryTarget::Normal, MemoryTarget::Low);
    }
}
