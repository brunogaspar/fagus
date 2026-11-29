//! Absolutely positioned and fixed replaced elements between their insets: sized by their natural
//! size and ratio rather than stretched, and centered by their auto margins (CSS 2.1 §10.3.8
//! and §10.6.5), as Chrome 157 lays them out. The numbers are Chrome's, measured with the same
//! documents and a 100 × 150 image.

use std::sync::Arc;

use super::{find, render_document_with};
use crate::{Image, ImageFormat, Images};

/// An image of `width` × `height` pixels in `format`, with natural sizes where `natural`.
fn image(format: ImageFormat, (width, height): (f32, f32), natural: bool) -> Arc<Image> {
    Arc::new(Image {
        data: Arc::new(Vec::new()),
        format,
        width,
        height,
        natural: (natural, natural),
        ratio: Some(width / height),
        inline: false,
        orientation: 1,
        filters: Arc::from([]),
        pad: 0,
    })
}

/// `pic.png`, 100 × 150 pixels, and `ratio.svg`, an SVG image with a ratio of 2 : 3 only.
fn images() -> Images {
    let mut images = Images::default();
    images.insert("pic.png", image(ImageFormat::Png, (100.0, 150.0), true));
    images.insert("ratio.svg", image(ImageFormat::Svg, (300.0, 450.0), false));
    images
}

/// The left, top, width and height of the box of class `a` in a containing block of 400 ×
/// 300px, in which `element` is absolutely positioned.
fn placed(element: &str) -> [f32; 4] {
    let (document, pages) = render_document_with(
        &format!(
            "<!DOCTYPE html><style>@page {{ size: 600px 600px; margin: 0 }} body {{ margin: 0 }}
               .a {{ position: absolute }}</style>
             <div class=cb style='position: relative; width: 400px; height: 300px'>{element}</div>"
        ),
        |_| images(),
    );
    let (left, top, _) = find(&pages[0], &document, "cb").expect("containing block");
    let (x, y, fragment) = find(&pages[0], &document, "a").expect(element);
    let round = |value: f32| (value * 100.0).round() / 100.0;
    [
        round(x - left),
        round(y - top),
        round(fragment.rect.width.to_px()),
        round(fragment.rect.height.to_px()),
    ]
}

#[test]
fn replaced_elements_between_insets_keep_their_ratio_and_center() {
    let cases = [
        // A width: the height follows through the ratio, the auto margins center the image.
        ("inset: 0; margin: auto; width: 40%", [120.0, 30.0, 160.0, 240.0]),
        // Neither size: the natural size.
        ("inset: 0; margin: auto", [150.0, 75.0, 100.0, 150.0]),
        // A height: the width follows through the ratio.
        (
            "inset: 0; margin: auto; height: 200px",
            [133.33, 50.0, 133.33, 200.0],
        ),
        ("inset: 0; margin: auto; height: 100%", [100.0, 0.0, 200.0, 300.0]),
        // Between the horizontal insets only, or with margins of zero (over-constrained: the
        // right and bottom insets are ignored).
        (
            "left: 0; right: 0; top: 10px; margin: 0 auto",
            [150.0, 10.0, 100.0, 150.0],
        ),
        ("inset: 0; margin: 0", [0.0, 0.0, 100.0, 150.0]),
        (
            "top: 0; bottom: 0; left: 10px; margin: auto 0; width: 40%",
            [10.0, 30.0, 160.0, 240.0],
        ),
        // Padding and borders around the content box, or inside a width of `border-box`.
        (
            "inset: 0; margin: auto; width: 40%; padding: 10px; border: 5px solid",
            [105.0, 15.0, 190.0, 270.0],
        ),
        (
            "inset: 0; margin: auto; width: 40%; box-sizing: border-box; padding: 10px",
            [120.0, 35.0, 160.0, 230.0],
        ),
        // `aspect-ratio` wins over the natural ratio of the image.
        (
            "inset: 0; margin: auto; aspect-ratio: 1 / 1",
            [150.0, 100.0, 100.0, 100.0],
        ),
        // As a content-based height did already.
        (
            "inset: 0; margin: auto; width: 40%; height: fit-content",
            [120.0, 30.0, 160.0, 240.0],
        ),
    ];
    for (style, expected) in cases {
        assert_eq!(
            placed(&format!("<img class=a src=pic.png style='{style}'>")),
            expected,
            "{style}"
        );
    }
    // A canvas sizes itself by its `width` and `height` attributes.
    assert_eq!(
        placed("<canvas class=a width=100 height=150 style='inset: 0; margin: auto; width: 40%'></canvas>"),
        [120.0, 30.0, 160.0, 240.0]
    );
}

#[test]
fn minimum_and_maximum_sizes_bound_replaced_elements_between_insets() {
    let cases = [
        ("max-width: 50px", [175.0, 112.5, 50.0, 75.0]),
        ("min-height: 240px", [120.0, 30.0, 160.0, 240.0]),
        ("max-height: 100px", [166.67, 100.0, 66.67, 100.0]),
        // A percentage of the containing block's height.
        ("max-height: 50%", [150.0, 75.0, 100.0, 150.0]),
    ];
    for (style, expected) in cases {
        let found = placed(&format!(
            "<img class=a src=pic.png style='inset: 0; margin: auto; {style}'>"
        ));
        assert!(
            found
                .iter()
                .zip(expected)
                .all(|(found, expected)| (found - expected).abs() < 0.05),
            "{style}: {found:?}"
        );
    }
}

#[test]
fn replaced_elements_with_a_ratio_only_fill_the_room_between_their_insets() {
    // An image without natural sizes is as wide as the room between its insets, its height
    // from the ratio.
    assert_eq!(
        placed("<img class=a src=ratio.svg style='left: 50px; right: 30px; top: 0; margin: 0'>"),
        [50.0, 0.0, 320.0, 480.0]
    );
    assert_eq!(
        placed("<img class=a src=ratio.svg style='inset: 0; margin: auto; width: 40%'>"),
        [120.0, 30.0, 160.0, 240.0]
    );
}

#[test]
fn stretch_alignment_still_stretches_replaced_elements() {
    let cases = [
        // Along both axes the ratio gives way.
        (
            "justify-self: stretch; align-self: stretch",
            [0.0, 0.0, 400.0, 300.0],
        ),
        ("align-self: stretch; width: 40%", [120.0, 0.0, 160.0, 300.0]),
        // Along one axis, the other size follows through the ratio.
        ("align-self: stretch", [100.0, 0.0, 200.0, 300.0]),
        ("height: stretch", [100.0, 0.0, 200.0, 300.0]),
        ("align-self: stretch; max-width: 50px", [175.0, 0.0, 50.0, 300.0]),
        // Other alignments center it.
        (
            "justify-self: center; align-self: center",
            [150.0, 75.0, 100.0, 150.0],
        ),
    ];
    for (style, expected) in cases {
        let found = placed(&format!(
            "<img class=a src=pic.png style='inset: 0; margin: auto; {style}'>"
        ));
        assert_eq!(found, expected, "{style}");
    }
}

#[test]
fn boxes_that_are_not_replaced_still_stretch_between_insets() {
    assert_eq!(
        placed("<div class=a style='inset: 0; margin: auto'></div>"),
        [0.0, 0.0, 400.0, 300.0]
    );
    // Nor are form controls, as in Chrome.
    assert_eq!(
        placed("<input class=a type=checkbox style='inset: 0; margin: auto'>"),
        [0.0, 0.0, 400.0, 300.0]
    );
}

#[test]
fn fixed_images_between_insets_keep_their_ratio_on_every_page() {
    // A watermark (GitHub issue 14): it was stretched to the height of the page area.
    let (document, pages) = render_document_with(
        "<!DOCTYPE html><style>@page { size: 500px 700px; margin: 50px } body { margin: 0 }
           p { height: 400px; margin: 0 }
           .a { position: fixed; inset: 0; margin: auto; width: 75% }</style>
         <img class=a src=pic.png><p></p><p></p><p></p>",
        |_| images(),
    );
    assert_eq!(pages.len(), 2);
    for page in &pages {
        let (x, y, fragment) = find(page, &document, "a").expect("watermark");
        assert_eq!(
            (x, y, fragment.rect.width.to_px(), fragment.rect.height.to_px()),
            (100.0, 125.0, 300.0, 450.0)
        );
    }
}
