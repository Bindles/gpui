gpui_renderer_d3d11: Coalesce packed glyph atlas uploads into one `UpdateSubresource` call per atlas page instead of one call per glyph, reducing Direct3D memory overhead while drawing text-heavy UI.
