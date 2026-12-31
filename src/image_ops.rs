use anyhow::Context;
use bytes::Bytes;

pub fn process_image(data: Bytes, width: Option<u32>) -> Result<(Bytes, String), anyhow::Error> {
    if image::guess_format(&data)? == image::ImageFormat::Png {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(data.as_ref()));
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(
            png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
        );
        let reader = decoder.read_info()?;
        if let Some(animation) = reader.info().animation_control {
            return Ok((
                encode_apng(reader, animation, width)?,
                "image/webp".to_string(),
            ));
        }
    }
    let img = image::load_from_memory(&data)?;

    let mut processed_img = img;

    if let Some(w) = width {
        processed_img = processed_img.resize(w, u32::MAX, image::imageops::FilterType::Lanczos3);
    }

    let memory = if processed_img.color().has_alpha() {
        let rgba = processed_img.into_rgba8();
        webp::Encoder::from_rgba(&rgba, rgba.width(), rgba.height()).encode_simple(false, 80.0)
    } else {
        let rgb = processed_img.into_rgb8();
        webp::Encoder::from_rgb(&rgb, rgb.width(), rgb.height()).encode_simple(false, 80.0)
    }
    .map_err(|e| anyhow::anyhow!("WebP encoding failed: {:?}", e))?;

    let content_type = "image/webp".to_string();

    // memory is webp::WebPMemory, we can get bytes from it
    // It implements Deref<Target=[u8]>
    Ok((Bytes::from(memory.to_vec()), content_type))
}

fn encode_apng(
    mut reader: png::Reader<std::io::Cursor<&[u8]>>,
    animation: png::AnimationControl,
    width: Option<u32>,
) -> anyhow::Result<Bytes> {
    let (w, h) = reader.info().size();
    let out_w = width.unwrap_or(w).max(1);
    let out_h = ((f64::from(out_w) / f64::from(w)) * f64::from(h))
        .round()
        .max(1.0) as u32;
    anyhow::ensure!(
        out_w <= 16383 && out_h <= 16383,
        "WebP dimensions out of range"
    );
    let loops = u16::try_from(animation.num_plays).context("WebP loop count out of range")?;

    // webp keeps both the borrowed RGBA frames and its own pictures
    // until assembly. Check the whole animation before allocating.
    let mut limits = image::Limits::default();
    let pixels = u64::from(out_w) * u64::from(out_h);
    let metadata = std::mem::size_of::<(image::RgbaImage, i32, webp::AnimFrame)>();
    limits.reserve(u64::from(animation.num_frames) * (8 * pixels + metadata as u64))?;
    let size = reader.output_buffer_size().context("PNG frame too large")?;
    limits.reserve_usize(size)?;
    limits.reserve_buffer(w, h, image::ColorType::Rgba8)?;
    limits.reserve_buffer(w, h, image::ColorType::Rgba8)?;
    let mut buffer = vec![0; size];
    let mut canvas = image::RgbaImage::new(w, h);
    let mut frames = Vec::new();
    let mut elapsed_ms: f64 = 0.0;
    let mut timestamp = 0;

    // A PNG default image without a preceding fcTL is a separate poster.
    if reader.info().frame_control.is_none() {
        reader.next_frame(&mut buffer)?;
    }
    for _ in 0..animation.num_frames {
        let output = reader.next_frame(&mut buffer)?;
        let fc = reader
            .info()
            .frame_control
            .context("missing APNG frame control")?;
        let previous = (fc.dispose_op == png::DisposeOp::Previous).then(|| canvas.clone());
        composite(&mut canvas, &buffer[..output.buffer_size()], &fc, &output)?;

        let image = if (w, h) == (out_w, out_h) {
            canvas.clone()
        } else {
            image::imageops::resize(&canvas, out_w, out_h, image::imageops::FilterType::Lanczos3)
        };
        frames.push((image, timestamp));

        // Round cumulative times so fractional frame delays do not drift.
        let denominator = if fc.delay_den == 0 { 100 } else { fc.delay_den };
        elapsed_ms += f64::from(fc.delay_num) * 1000.0 / f64::from(denominator);
        let end = i32::try_from(elapsed_ms.round() as u64).context("WebP animation too long")?;
        anyhow::ensure!(end - timestamp < 1 << 24, "WebP frame delay out of range");
        timestamp = end;

        if let Some(previous) = previous {
            canvas = previous;
        } else if fc.dispose_op == png::DisposeOp::Background {
            for y in fc.y_offset..fc.y_offset + fc.height {
                for x in fc.x_offset..fc.x_offset + fc.width {
                    canvas.put_pixel(x, y, image::Rgba([0; 4]));
                }
            }
        }
    }
    reader.finish()?;

    let mut config = webp::WebPConfig::new().map_err(|_| anyhow::anyhow!("invalid WebP config"))?;
    config.quality = 80.0;
    let mut encoder = webp::AnimEncoder::new(out_w, out_h, &config);
    encoder.set_loop_count(i32::from(loops));
    for (image, start) in &frames {
        // webp 0.3 finalizes at timestamp zero. Offsetting all starts by
        // the total duration preserves the last frame's delay too.
        encoder.add_frame(webp::AnimFrame::from_rgba(
            image,
            out_w,
            out_h,
            start - timestamp,
        ));
    }
    let encoded = encoder
        .try_encode()
        .map_err(|e| anyhow::anyhow!("animated WebP encoding failed: {e:?}"))?;
    Ok(Bytes::from(encoded.to_vec()))
}

// png normalizes both 8-bit and 16-bit input to RGBA or grayscale + alpha.
// Apply each subframe at its original offset before resizing the canvas.
fn composite(
    canvas: &mut image::RgbaImage,
    data: &[u8],
    fc: &png::FrameControl,
    output: &png::OutputInfo,
) -> anyhow::Result<()> {
    use image::Pixel;
    let channels = output.color_type.samples();
    for (y, row) in data.chunks_exact(output.line_size).enumerate() {
        for (x, bytes) in row.chunks_exact(channels).enumerate() {
            let src = match *bytes {
                [r, g, b, a] => image::Rgba([r, g, b, a]),
                [g, a] => image::Rgba([g, g, g, a]),
                _ => anyhow::bail!("unexpected APNG pixel format"),
            };
            let dst = canvas.get_pixel_mut(fc.x_offset + x as u32, fc.y_offset + y as u32);
            match fc.blend_op {
                png::BlendOp::Source => *dst = src,
                png::BlendOp::Over => dst.blend(&src),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    fn png_fixture(width: u32, height: u32) -> Bytes {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(
            width,
            height,
            Rgba([25, 50, 75, 255]),
        ));
        let mut encoded = Cursor::new(Vec::new());
        image.write_to(&mut encoded, ImageFormat::Png).unwrap();
        Bytes::from(encoded.into_inner())
    }

    #[test]
    fn converts_input_to_webp() {
        let (encoded, content_type) = process_image(png_fixture(4, 2), None).unwrap();

        assert_eq!(content_type, "image/webp");
        assert_eq!(image::guess_format(&encoded).unwrap(), ImageFormat::WebP);
    }

    #[test]
    fn resizes_to_requested_width_preserving_aspect_ratio() {
        let (encoded, _) = process_image(png_fixture(4, 2), Some(2)).unwrap();
        let resized = image::load_from_memory(&encoded).unwrap();

        assert_eq!(resized.width(), 2);
        assert_eq!(resized.height(), 1);
    }

    fn apng_fixture(depth: png::BitDepth, loops: u32, poster: bool) -> Bytes {
        let mut data = Vec::new();
        let mut encoder = png::Encoder::new(&mut data, 8, 4);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(depth);
        encoder.set_animated(4, loops).unwrap();
        encoder.set_sep_def_img(poster).unwrap();
        let mut writer = encoder.write_header().unwrap();
        let pixels = |color: [u8; 4], count| {
            let bytes = color.repeat(count);
            if depth == png::BitDepth::Sixteen {
                bytes.into_iter().flat_map(|x| [x, x]).collect()
            } else {
                bytes
            }
        };
        if poster {
            writer.write_image_data(&pixels([255; 4], 32)).unwrap();
        }
        writer.set_frame_delay(1, 20).unwrap();
        writer
            .write_image_data(&pixels([255, 0, 0, 255], 32))
            .unwrap();
        writer.set_frame_delay(5, 0).unwrap();
        writer.set_blend_op(png::BlendOp::Over).unwrap();
        writer.set_dispose_op(png::DisposeOp::Previous).unwrap();
        writer
            .write_image_data(&pixels([255, 255, 255, 128], 32))
            .unwrap();
        writer.set_blend_op(png::BlendOp::Source).unwrap();
        writer.set_frame_dimension(4, 4).unwrap();
        writer.set_frame_delay(1, 10).unwrap();
        writer.set_dispose_op(png::DisposeOp::Background).unwrap();
        writer
            .write_image_data(&pixels([0, 255, 0, 255], 16))
            .unwrap();
        writer.set_frame_position(4, 0).unwrap();
        writer.set_frame_delay(1, 4).unwrap();
        writer
            .write_image_data(&pixels([0, 0, 255, 255], 16))
            .unwrap();
        writer.finish().unwrap();
        Bytes::from(data)
    }

    #[test]
    fn preserves_apng_animation_and_timing() {
        use image::{codecs::webp::WebPDecoder, metadata::LoopCount, AnimationDecoder};
        for (depth, loops, poster, width) in [
            (png::BitDepth::Eight, 3, false, None),
            (png::BitDepth::Eight, 0, true, Some(4)),
            (png::BitDepth::Sixteen, 1, false, None),
        ] {
            let (encoded, content_type) =
                process_image(apng_fixture(depth, loops, poster), width).unwrap();
            assert_eq!(content_type, "image/webp");
            let decoder = WebPDecoder::new(Cursor::new(&encoded)).unwrap();
            assert!(decoder.has_animation());
            let plays = match decoder.loop_count() {
                LoopCount::Infinite => 0,
                LoopCount::Finite(n) => n.get(),
            };
            assert_eq!(plays, loops);
            // Use libwebp for the composited pixels. The image crate's
            // WebP decoder ignores disposal to the background by default.
            let frames = webp::AnimDecoder::new(&encoded).decode().unwrap();
            assert_eq!(frames.len(), 4);
            let w = width.unwrap_or(8);
            let frames = frames.get_frames(0..4).unwrap();
            for (frame, end_ms) in frames.iter().zip([50, 100, 200, 450]) {
                assert_eq!((frame.width(), frame.height()), (w, w / 2));
                assert_eq!(frame.get_time_ms(), end_ms);
            }
            // Skip the poster, blend white over red, then restore the red
            // before drawing green. Clear the green patch before blue.
            let pixels: Vec<_> = frames
                .iter()
                .map(|f| DynamicImage::from(f).into_rgba8())
                .collect();
            assert!(pixels[0][(0, 0)][0] > 200);
            assert!(pixels[0][(0, 0)][1] < 50);
            assert!((105..155).contains(&pixels[1][(0, 0)][1]));
            assert!(pixels[2][(0, 0)][1] > 200);
            assert!(pixels[2][(w - 1, 0)][0] > 200);
            assert!(pixels[2][(w - 1, 0)][1] < 50);
            assert!(pixels[3][(0, 0)][3] < 16);
            assert!(pixels[3][(w - 1, 0)][2] > 200);
        }
    }

    #[test]
    fn rejects_incomplete_or_unrepresentable_animations() {
        let data = apng_fixture(png::BitDepth::Eight, 0, false);
        assert!(process_image(data.slice(..data.len() / 2), None).is_err());
        assert!(process_image(data.clone(), Some(10000)).is_err());
        assert!(process_image(data, Some(16384)).is_err());
        let too_many_plays = apng_fixture(png::BitDepth::Eight, 65536, false);
        assert!(process_image(too_many_plays, None).is_err());
    }

    #[test]
    fn rejects_non_image_input() {
        assert!(process_image(Bytes::from_static(b"not an image"), Some(2)).is_err());
    }
}
