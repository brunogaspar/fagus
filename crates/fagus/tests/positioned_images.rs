//! Images positioned between their insets, from the document to the layout: PNG files, `<svg>`
//! elements and SVG files keep their ratio and are centered by their auto margins (CSS 2.1
//! §10.3.8 and §10.6.5), as in Chrome 157, whose numbers these are.

use fagus::{Document, Engine};

/// A grey PNG of 100 × 150 pixels.
const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAGQAAACWCAAAAAAN03KaAAAATUlEQVR42u3NMQEAAAwCIKMb3RTbBQVIH0QikUgkEolEIpFIJBKJRCKRSCQSiUQikUgkEolEIpFIJBKJRCKRSCQSiUQikUgkEolEIrkw3XhNtGUdDXAAAAAASUVORK5CYII=";

/// Points per CSS pixel.
const POINTS: f32 = 0.75;

/// The left, top, width and height in CSS px of the first box of each element with an `id` in
/// `body`, on pages of `page` without margins.
fn boxes(page: &str, body: &str) -> Vec<(String, [f32; 4])> {
    let html = format!(
        "<!DOCTYPE html><html lang=en><title>Images</title>\
         <style>@page {{ size: {page}; margin: 0 }} body {{ margin: 0 }}</style>{body}"
    );
    let layout = Engine::new()
        .render(&Document::html(html).report_layout(true))
        .expect("rendered")
        .layout
        .expect("layout");
    layout
        .elements
        .iter()
        .filter_map(|element| {
            let placed = element.boxes.first()?;
            let px = |value: f32| (value / POINTS * 100.0).round() / 100.0;
            Some((
                element.id.clone(),
                [px(placed.x), px(placed.y), px(placed.width), px(placed.height)],
            ))
        })
        .collect()
}

#[test]
fn svg_images_between_insets_keep_their_ratio() {
    let sized =
        "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='20' height='30'%3E%3C/svg%3E";
    let ratio = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 2 3'%3E%3C/svg%3E";
    let style = "position: absolute; inset: 0; margin: auto";
    let cases = [
        // An `<svg>` element with a ratio only, and one with a size of its own.
        (
            format!(
                "<svg id=image viewBox='0 0 2 3' style='{style}; width: 40%'><rect width=2 height=3 /></svg>"
            ),
            [120.0, 30.0, 160.0, 240.0],
        ),
        (
            format!(
                "<svg id=image width=20 height=30 viewBox='0 0 2 3' style='{style}'><rect width=2 height=3 /></svg>"
            ),
            [190.0, 135.0, 20.0, 30.0],
        ),
        // SVG files.
        (
            format!("<img id=image src=\"{sized}\" alt='' style='{style}'>"),
            [190.0, 135.0, 20.0, 30.0],
        ),
        (
            format!("<img id=image src=\"{sized}\" alt='' style='{style}; width: 40%'>"),
            [120.0, 30.0, 160.0, 240.0],
        ),
        (
            format!("<img id=image src=\"{ratio}\" alt='' style='{style}; width: 40%'>"),
            [120.0, 30.0, 160.0, 240.0],
        ),
        // A PNG file.
        (
            format!("<img id=image src=\"{PNG}\" alt='' style='{style}'>"),
            [150.0, 75.0, 100.0, 150.0],
        ),
    ];
    for (element, expected) in cases {
        let found = boxes(
            "400px 300px",
            &format!("<div id=box style='position: relative; width: 400px; height: 300px'>{element}</div>"),
        );
        assert_eq!(
            found[0],
            ("box".to_owned(), [0.0, 0.0, 400.0, 300.0]),
            "{element}"
        );
        assert_eq!(found[1], ("image".to_owned(), expected), "{element}");
    }
}

#[test]
fn fixed_watermarks_keep_their_ratio() {
    // GitHub issue 14: the image was stretched to the height of the page area. 210mm × 297mm
    // less margins of 20mm leave 642.52 × 971.34px; 75% of that wide, it is 2 : 3 and centered.
    let html = format!(
        "<!DOCTYPE html><html lang=en><title>Watermark</title><style>
           @page {{ size: 210mm 297mm; margin: 20mm }} body {{ margin: 0 }} p {{ height: 400px; margin: 0 }}
           .mark {{ position: fixed; inset: 0; margin: auto; width: 75% }}</style>
         <img id=mark class=mark src=\"{PNG}\" alt=''><p></p><p></p><p></p>"
    );
    let layout = Engine::new()
        .render(&Document::html(html).report_layout(true))
        .expect("rendered")
        .layout
        .expect("layout");
    let mark = layout.element("mark").expect("watermark");
    assert_eq!(mark.pages(), [1, 2]);
    for placed in &mark.boxes {
        let (width, height) = (placed.width / POINTS, placed.height / POINTS);
        assert!((height / width - 1.5).abs() < 0.001, "{width} × {height}");
        // (To within a pixel.)
        assert!((width - 481.89).abs() < 1.0, "{width}");
        // Centered in the page area, which starts 75.59px from the top of the page.
        let top = placed.y / POINTS - 75.59;
        assert!((top - (971.34 - height) / 2.0).abs() < 1.0, "{top}");
    }
}
