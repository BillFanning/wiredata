//! The renderer gives the same text however the stream is split into reads
//! (ADR-018), in every mode and encoding.
#![no_main]

use libfuzzer_sys::fuzz_target;
use listener::display::{
    CharacterRendering, DisplayEncoding, DisplayMode, DisplayView, StreamRenderer,
};

fuzz_target!(|data: &[u8]| {
    let [mode, encoding, rendering, cut_count, rest @ ..] = data else {
        return;
    };
    let view = DisplayView {
        mode: [DisplayMode::Raw, DisplayMode::Rendered, DisplayMode::Hex][usize::from(*mode) % 3],
        encoding: [
            DisplayEncoding::Ascii,
            DisplayEncoding::Utf8,
            DisplayEncoding::Utf16Le,
            DisplayEncoding::Utf16Be,
            DisplayEncoding::Latin1,
        ][usize::from(*encoding) % 5],
        character_rendering: [
            CharacterRendering::Native,
            CharacterRendering::Token,
            CharacterRendering::Glyph,
            CharacterRendering::HexEscape,
        ][usize::from(*rendering) % 4],
        hex_bytes_per_line: 0,
        ..DisplayView::default()
    };
    let cut_count = usize::from(*cut_count % 8).min(rest.len());
    let (cuts, stream) = rest.split_at(cut_count);

    let mut whole = StreamRenderer::new(view.clone());
    let expected = whole.render_chunk(stream, &[]) + &whole.finish();

    let mut cuts: Vec<usize> = cuts
        .iter()
        .map(|c| usize::from(*c).min(stream.len()))
        .collect();
    cuts.sort_unstable();
    let mut split = StreamRenderer::new(view);
    let mut got = String::new();
    let mut start = 0;
    for cut in cuts {
        got += &split.render_chunk(&stream[start..cut], &[]);
        start = cut;
    }
    got += &split.render_chunk(&stream[start..], &[]);
    got += &split.finish();
    assert_eq!(got, expected);
});
