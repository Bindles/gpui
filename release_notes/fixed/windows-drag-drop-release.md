gpui_platform_windows: Revoke a window's drag-drop target when Windows destroys the window before GPUI closes it, so OLE releases its reference to the window and its renderer.
