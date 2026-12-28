use super::{RenderProfile, RenderStageBreakdown, SVG_FONT_DB};
use anyhow::{Context, ensure};
use mermaid_rs_renderer::{
    config::LayoutConfig,
    ir::DiagramKind,
    layout::compute_layout,
    parser::parse_mermaid,
    render::{measure_svg_dimensions, render_svg_with_dimensions},
    theme::Theme,
};
use std::{path::Path, time::Instant};

pub(super) fn render_png(
    source: &str,
    output: &Path,
    target: (u32, u32),
    (nodes, edges): (usize, usize),
    profile: RenderProfile,
) -> anyhow::Result<RenderStageBreakdown> {
    const MAX_NODES: usize = 100;
    const MAX_EDGES: usize = 200;
    ensure!(
        nodes <= MAX_NODES && edges <= MAX_EDGES,
        "Diagram too complex ({nodes} nodes, {edges} edges). Max: {MAX_NODES} nodes, {MAX_EDGES} edges."
    );

    let theme = terminal_theme();
    let spacing = if nodes + edges > 30 { 96.0 } else { 80.0 };
    let config = LayoutConfig {
        node_spacing: spacing,
        rank_spacing: spacing,
        node_padding_x: 40.0,
        node_padding_y: 20.0,
        preferred_aspect_ratio: profile.preferred_aspect_ratio(),
        ..Default::default()
    };
    let start = Instant::now();
    let parsed = parse_mermaid(source).context("Mermaid parse error")?;
    ensure!(
        parsed.graph.kind != DiagramKind::Flowchart
            || !parsed.graph.nodes.is_empty()
            || !parsed.graph.subgraphs.is_empty(),
        "Flowchart has no renderable nodes or subgraphs"
    );
    let layout = compute_layout(&parsed.graph, &theme, &config);
    let layout_ms = start.elapsed().as_secs_f32() * 1000.0;

    let start = Instant::now();
    let natural = measure_svg_dimensions(&layout, &config, None);
    let width = natural.width.max(1.0);
    let height = natural.height.max(1.0);
    let scale = (target.0 as f32 / width)
        .min(target.1 as f32 / height)
        .max(0.0001);
    let fitted = Some(((width * scale).max(1.0), (height * scale).max(1.0)));
    let svg = render_svg_with_dimensions(&layout, &theme, &config, fitted);
    let tree = usvg::Tree::from_str(
        &svg,
        &usvg::Options {
            font_family: primary_font_family(&theme.font_family),
            fontdb: SVG_FONT_DB.clone(),
            ..Default::default()
        },
    )?;
    let size = tree.size().to_int_size();
    let svg_ms = start.elapsed().as_secs_f32() * 1000.0;

    let start = Instant::now();
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size.width(), size.height())
        .context("failed to allocate diagram pixmap")?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::default(),
        &mut pixmap.as_mut(),
    );
    pixmap.save_png(output)?;
    Ok(RenderStageBreakdown {
        layout_ms,
        svg_ms,
        png_ms: start.elapsed().as_secs_f32() * 1000.0,
        measured_width: size.width(),
        measured_height: size.height(),
        viewbox_width: natural.viewbox_width.round() as u32,
        viewbox_height: natural.viewbox_height.round() as u32,
    })
}

fn primary_font_family(fonts: &str) -> String {
    let mut families = fonts.split(',').map(|s| s.trim().trim_matches('"'));
    let first = families.clone().next();
    families
        .find(|family| {
            SVG_FONT_DB
                .query(&usvg::fontdb::Query {
                    families: &[usvg::fontdb::Family::Name(family)],
                    ..Default::default()
                })
                .is_some()
        })
        .or(first)
        .unwrap_or("sans-serif")
        .to_owned()
}

fn terminal_theme() -> Theme {
    Theme {
        background: "#00000000".into(),
        font_family: "Inter, ui-sans-serif, system-ui, -apple-system, Segoe UI, \
                      \"Noto Sans\", \"DejaVu Sans\", \"Liberation Sans\", sans-serif"
            .into(),
        font_size: 15.0,
        primary_color: "#313244".into(),
        primary_text_color: "#cdd6f4".into(),
        primary_border_color: "#b4befe".into(),
        line_color: "#74c7ec".into(),
        secondary_color: "#45475a".into(),
        tertiary_color: "#1e1e2e".into(),
        edge_label_background: "#1e1e2eee".into(),
        cluster_background: "#181825d9".into(),
        cluster_border: "#6c7086".into(),
        text_color: "#cdd6f4".into(),
        sequence_actor_fill: "#313244".into(),
        sequence_actor_border: "#89b4fa".into(),
        sequence_actor_line: "#7f849c".into(),
        sequence_note_fill: "#45475a".into(),
        sequence_note_border: "#f9e2af".into(),
        sequence_activation_fill: "#1e1e2e".into(),
        sequence_activation_border: "#cba6f7".into(),
        git_colors: [
            "#b4befe", "#89b4fa", "#94e2d5", "#a6e3a1", "#f9e2af", "#fab387", "#eba0ac", "#f5c2e7",
        ]
        .map(String::from),
        git_inv_colors: [
            "#cba6f7", "#74c7ec", "#89dceb", "#94e2d5", "#fab387", "#f38ba8", "#eba0ac", "#f2cdcd",
        ]
        .map(String::from),
        git_branch_label_colors: ["#1e1e2e"; 8].map(String::from),
        git_commit_label_color: "#cdd6f4".into(),
        git_commit_label_background: "#313244".into(),
        git_tag_label_color: "#1e1e2e".into(),
        git_tag_label_background: "#b4befe".into(),
        git_tag_label_border: "#cba6f7".into(),
        pie_colors: [
            "#cba6f7", "#b4befe", "#89b4fa", "#74c7ec", "#89dceb", "#94e2d5", "#a6e3a1", "#f9e2af",
            "#fab387", "#eba0ac", "#f38ba8", "#f5c2e7",
        ]
        .map(String::from),
        pie_title_text_size: 24.0,
        pie_title_text_color: "#cdd6f4".into(),
        pie_section_text_size: 15.0,
        pie_section_text_color: "#1e1e2e".into(),
        pie_legend_text_size: 15.0,
        pie_legend_text_color: "#bac2de".into(),
        pie_stroke_color: "#181825".into(),
        pie_stroke_width: 1.4,
        pie_outer_stroke_width: 1.6,
        pie_outer_stroke_color: "#45475a".into(),
        pie_opacity: 0.92,
    }
}
