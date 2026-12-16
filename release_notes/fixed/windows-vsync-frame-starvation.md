gpui_platform_windows: Deliver vsync frame requests as posted messages instead of `WM_PAINT` invalidations, so sustained input and background updates cannot starve presentation.
