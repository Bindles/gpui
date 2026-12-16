gpui_platform_windows: Skip queued activation updates after a window is destroyed, so closing a window does not dispatch a stale active-status change for a removed GPUI window.
