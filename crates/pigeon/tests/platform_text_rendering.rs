use gpui::{FontRun, PlatformTextSystem, RenderGlyphParams, point, px};
use gpui_platform::current_platform;
use noon::NoonFonts;

fn assert_sample_rasterizes_ink(text_system: &dyn PlatformTextSystem, sample: &str) {
    let fonts = NoonFonts::among(&text_system.all_font_names());
    let font_id = text_system
        .font_id(&fonts.ui)
        .expect("the font of the interface should resolve");
    let font_size = px(14.0);
    let layout = text_system.layout_line(
        sample,
        font_size,
        &[FontRun {
            font_id,
            len: sample.len(),
        }],
    );

    assert!(
        !layout.runs.is_empty(),
        "shaped line for {sample:?} produced zero glyph runs"
    );

    let mut inked_glyph_count = 0usize;
    for run in &layout.runs {
        for glyph in &run.glyphs {
            let params = RenderGlyphParams {
                font_id: run.font_id,
                glyph_id: glyph.id,
                font_size,
                subpixel_variant: point(0, 0),
                scale_factor: 2.0,
                is_emoji: glyph.is_emoji,
                subpixel_rendering: false,
                dilation: 0,
            };
            let raster_bounds = text_system
                .glyph_raster_bounds(&params)
                .expect("glyph_raster_bounds should succeed");
            if raster_bounds.size.width.0 == 0 || raster_bounds.size.height.0 == 0 {
                continue;
            }
            let (bitmap_size, bitmap_bytes) = text_system
                .rasterize_glyph(&params, raster_bounds)
                .expect("rasterize_glyph should succeed");
            if bitmap_size.width.0 > 0
                && bitmap_size.height.0 > 0
                && bitmap_bytes.iter().any(|&alpha| alpha > 0)
            {
                inked_glyph_count += 1;
            }
        }
    }

    assert!(
        inked_glyph_count > 0,
        "sample {sample:?} rasterized zero non-empty glyph bitmaps"
    );
}

fn main() {
    let platform = current_platform(true);
    let text_system = platform.text_system();

    let available_fonts = text_system.all_font_names();
    assert!(
        !available_fonts.is_empty(),
        "platform text system returned zero fonts (NoopTextSystem fallback active)"
    );

    assert_sample_rasterizes_ink(text_system.as_ref(), "Pigeon Inbox");
    assert_sample_rasterizes_ink(text_system.as_ref(), "글씨 한글 메일 확인");
}
