gpui_platform_windows: Skip queued activation, attention, and minimize operations after a window is destroyed, so a recycled HWND in another process is never shown or activated.
