use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSBitmapImageRep, NSCompositingOperation, NSFont, NSFontWeightSemibold, NSGraphicsContext,
    NSImage, NSImageSymbolConfiguration,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetBytesPerRow,
    CGBitmapContextGetData, CGBlendMode, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGInterpolationQuality,
};

use super::{build_cached_text_line, build_text_attrs};

const SIDE: f64 = 20.0;
const CORNER_RADIUS: f64 = 3.0;
const INSET: f64 = 3.0;
const CONTENT_SIZE: f64 = SIDE - 2.0 * INSET;
const MAX_LABEL_WIDTH: f64 = 160.0;
const RETINA_SCALE: f64 = 2.0;

pub(super) fn symbol(symbol: &NSImage) -> Option<Retained<NSImage>> {
    let configuration =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(CONTENT_SIZE, unsafe {
            NSFontWeightSemibold
        });
    let configuration = configuration.configurationByApplyingConfiguration(
        &NSImageSymbolConfiguration::configurationPreferringMonochrome(),
    );
    let symbol = symbol.imageWithSymbolConfiguration(&configuration)?;
    let size = symbol.size();
    let color_space = CGColorSpace::new_device_rgb()?;
    // SF Symbol layout rects include alignment and typography metrics. Measure
    // the actual artwork before fitting it into the badge's content area.
    let sample = Bitmap::new(size, RETINA_SCALE, &color_space)?;
    sample.draw_symbol(&symbol, CGRect::new(CGPoint::ZERO, size));
    let ink = sample.ink()?.bounds;
    let scale = CONTENT_SIZE / ink.size.width.max(ink.size.height);
    let destination = CGRect::new(
        CGPoint::new(
            SIDE / 2.0 - (ink.origin.x + ink.size.width / 2.0) * scale,
            SIDE / 2.0 - (ink.origin.y + ink.size.height / 2.0) * scale,
        ),
        CGSize::new(size.width * scale, size.height * scale),
    );

    compose(CGSize::new(SIDE, SIDE), &color_space, |glyph| {
        glyph.draw_symbol(&symbol, destination);
    })
}

pub(super) fn label(label: &str) -> Option<Retained<NSImage>> {
    let color_space = CGColorSpace::new_device_rgb()?;
    let attrs = build_text_attrs(&NSFont::menuBarFontOfSize(0.0));
    let line = build_cached_text_line(label, &attrs)?.line;
    let measure = Bitmap::new(CGSize::new(SIDE, SIDE), RETINA_SCALE, &color_space)?;
    let ink = unsafe { line.image_bounds(Some(&measure.context)) };
    if ink.size.width <= 0.0
        || ink.size.height <= 0.0
        || !ink.size.width.is_finite()
        || !ink.size.height.is_finite()
    {
        return None;
    }

    let scale = (CONTENT_SIZE / ink.size.height).min(1.0);
    let width = ((ink.size.width * scale).ceil() + 2.0 * INSET).max(SIDE);
    // Use the native title when the full name cannot fit a readable badge.
    if width > MAX_LABEL_WIDTH {
        return None;
    }
    let baseline = CGPoint::new(
        width / 2.0 - (ink.origin.x + ink.size.width / 2.0) * scale,
        SIDE / 2.0 - (ink.origin.y + ink.size.height / 2.0) * scale,
    );
    compose(CGSize::new(width, SIDE), &color_space, |glyph| {
        let context = Some(glyph.context.as_ref());
        CGContext::translate_ctm(context, baseline.x, baseline.y);
        CGContext::scale_ctm(context, scale, scale);
        CGContext::set_text_position(context, 0.0, 0.0);
        unsafe { line.draw(&glyph.context) };
    })
}

/// AppKit picks the matching representation when the status item moves between displays.
fn compose(
    size: CGSize,
    color_space: &CGColorSpace,
    draw_mask: impl Fn(&Bitmap),
) -> Option<Retained<NSImage>> {
    let image = NSImage::initWithSize(NSImage::alloc(), size);
    for scale in [1.0, RETINA_SCALE] {
        let glyph = Bitmap::new(size, scale, color_space)?;
        draw_mask(&glyph);
        // Account for strokes snapping differently at each scale.
        // Move the rendered mask by whole pixels to preserve its edges.
        let ink = glyph.ink()?;
        let center_offset = |side: f64, origin: f64, extent: f64, centroid: f64| {
            let geometric = (side / 2.0 - origin - extent / 2.0) * scale;
            let optical = (side / 2.0 - centroid) * scale;
            // When the bounds land halfway between two pixel positions, choose
            // the one that brings the ink's visual weight closer to the center.
            optical.round().clamp(geometric.floor(), geometric.ceil()) / scale
        };
        let mask_rect = CGRect::new(
            CGPoint::new(
                center_offset(
                    size.width,
                    ink.bounds.origin.x,
                    ink.bounds.size.width,
                    ink.centroid.x,
                ),
                center_offset(
                    size.height,
                    ink.bounds.origin.y,
                    ink.bounds.size.height,
                    ink.centroid.y,
                ),
            ),
            size,
        );
        let badge = Bitmap::new(size, scale, color_space)?;
        let cg = Some(badge.context.as_ref());
        CGContext::set_rgb_fill_color(cg, 0.0, 0.0, 0.0, 1.0);
        super::add_rounded_rect(&badge.context, 0.0, 0.0, size.width, size.height, CORNER_RADIUS);
        CGContext::fill_path(cg);
        CGContext::set_blend_mode(cg, CGBlendMode::DestinationOut);
        CGContext::set_interpolation_quality(cg, CGInterpolationQuality::None);
        let glyph_image = glyph.image()?;
        CGContext::draw_image(cg, mask_rect, Some(&glyph_image));
        let badge_image = badge.image()?;
        let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), &badge_image);
        rep.setSize(size);
        image.addRepresentation(&rep);
    }
    image.setTemplate(true);
    Some(image)
}

struct Bitmap {
    context: CFRetained<CGContext>,
    width: usize,
    height: usize,
    scale: f64,
}

struct Ink {
    bounds: CGRect,
    centroid: CGPoint,
}

impl Bitmap {
    fn new(size: CGSize, scale: f64, color_space: &CGColorSpace) -> Option<Self> {
        let width = (size.width * scale).ceil() as usize;
        let height = (size.height * scale).ceil() as usize;
        if width == 0 || height == 0 {
            return None;
        }
        // A null data pointer lets Core Graphics allocate and own the RGBA buffer.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                0,
                Some(color_space),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }?;
        CGContext::clear_rect(
            Some(&context),
            CGRect::new(CGPoint::ZERO, CGSize::new(width as f64, height as f64)),
        );
        CGContext::scale_ctm(Some(&context), scale, scale);
        Some(Self { context, width, height, scale })
    }

    fn draw_symbol(&self, symbol: &NSImage, destination: CGRect) {
        NSGraphicsContext::saveGraphicsState_class();
        let context = NSGraphicsContext::graphicsContextWithCGContext_flipped(&self.context, false);
        NSGraphicsContext::setCurrentContext(Some(&context));
        unsafe {
            symbol.drawInRect_fromRect_operation_fraction_respectFlipped_hints(
                destination,
                CGRect::ZERO,
                NSCompositingOperation::SourceOver,
                1.0,
                false,
                None,
            );
        }
        NSGraphicsContext::restoreGraphicsState_class();
    }

    fn ink(&self) -> Option<Ink> {
        let stride = CGBitmapContextGetBytesPerRow(Some(&self.context));
        let data = CGBitmapContextGetData(Some(&self.context)).cast::<u8>();
        let data = std::ptr::NonNull::new(data)?;
        // SAFETY: The context owns a stride-by-height RGBA buffer. Drawing has
        // finished and no code writes to it while scanning the alpha channel.
        let bytes = unsafe { std::slice::from_raw_parts(data.as_ptr(), stride * self.height) };
        let (mut left, mut top, mut right, mut bottom) = (self.width, self.height, 0, 0);
        let (mut coverage, mut moment_x, mut moment_y) = (0.0, 0.0, 0.0);
        for (y, row) in bytes.chunks_exact(stride).enumerate() {
            for (x, rgba) in row[..self.width * 4].chunks_exact(4).enumerate() {
                let alpha = rgba[3];
                if alpha == 0 {
                    continue;
                }
                let weight = f64::from(alpha);
                coverage += weight;
                moment_x += weight * (x as f64 + 0.5);
                moment_y += weight * (y as f64 + 0.5);
                // Faint antialiasing fringes should not pull the visible mark
                // away from the center.
                if alpha > u8::MAX / 5 {
                    left = left.min(x);
                    top = top.min(y);
                    right = right.max(x + 1);
                    bottom = bottom.max(y + 1);
                }
            }
        }
        if left >= right || top >= bottom {
            return None;
        }
        // Bitmap rows run downward, while AppKit image coordinates run upward.
        Some(Ink {
            bounds: CGRect::new(
                CGPoint::new(
                    left as f64 / self.scale,
                    (self.height - bottom) as f64 / self.scale,
                ),
                CGSize::new(
                    (right - left) as f64 / self.scale,
                    (bottom - top) as f64 / self.scale,
                ),
            ),
            centroid: CGPoint::new(
                moment_x / coverage / self.scale,
                (self.height as f64 - moment_y / coverage) / self.scale,
            ),
        })
    }

    fn image(&self) -> Option<CFRetained<CGImage>> {
        CGBitmapContextCreateImage(Some(&self.context))
    }
}
