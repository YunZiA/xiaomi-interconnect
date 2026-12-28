//! 预览由后台解码，图片内容只通过带账号代次的云会话传输。切换笔记后忽略迟到的结果。

use super::*;
use crate::application_api::{AppResult, CloudSession};
use crate::i18n::{current_locale, tr, Locale};
use crate::note_document::MAX_IMAGE_BYTES;
use anyhow::{ensure, Context as _};
use base64::{engine::general_purpose::STANDARD, Engine};
use gpui::{PathPromptOptions, RenderImage};
use image::{ImageFormat, ImageReader};
use std::{
    io::{Cursor, Read},
    sync::Arc,
};

fn preview(bytes: &[u8]) -> anyhow::Result<Arc<RenderImage>> {
    ensure!(
        bytes.len() <= MAX_IMAGE_BYTES,
        "{}",
        tr("图片不能超过 16 MB", "Image must be 16 MB or smaller")
    );
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    ensure!(
        matches!(
            reader.format(),
            Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::Gif)
        ),
        "{}",
        tr(
            "请选择 JPEG、PNG 或 GIF 图片",
            "Please select a JPEG, PNG, or GIF image"
        )
    );
    let (w, h) = reader
        .into_dimensions()
        .context(tr("无法读取图片尺寸", "Unable to read image dimensions"))?;
    ensure!(
        w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 40_000_000,
        "{}",
        tr("图片尺寸过大或无效", "Image dimensions are invalid or too large")
    );
    let image = image::load_from_memory(bytes).context(tr("无法读取图片", "Unable to read image"))?;
    let mut pixels = if w > 1400 || h > 1400 {
        image.thumbnail(1400, 1400)
    } else {
        image
    }
    .into_rgba8();
    // GPUI 的纹理使用 BGRA 通道顺序，上传时仍保留原图字节。
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

fn read_image(path: std::path::PathBuf) -> anyhow::Result<(Arc<[u8]>, Arc<RenderImage>)> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .context(tr("无法打开图片", "Unable to open image"))?
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    let image = preview(&data)?;
    Ok((data.into(), image))
}

#[cfg(test)]
#[test]
fn preview_converts_rgba_to_bgra_and_rejects_invalid_images() {
    let mut bytes = Cursor::new(Vec::new());
    let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([253, 101, 3, 255]));
    pixel.write_to(&mut bytes, ImageFormat::Png).unwrap();
    let image = preview(bytes.get_ref()).unwrap();
    assert_eq!(image.as_bytes(0).unwrap(), &[3, 101, 253, 255]);
    assert!(preview(b"invalid image").is_err());
}

pub(super) async fn upload_image(session: &CloudSession, bytes: Arc<[u8]>) -> AppResult<Arc<str>> {
    session
        .upload_note_image(STANDARD.encode(bytes))
        .await
        .map(Arc::from)
}

impl CloudNotesView {
    pub(super) fn pick_note_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr("插入笔记图片", "Insert image").into()),
        });
        let generation = self.note_load_generation;
        let account = self.account_generation;
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let result = cx.background_spawn(async move { read_image(path) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if account != this.account_generation
                    || this.note_load_generation != generation
                    || !this.editor_available(cx)
                {
                    return;
                }
                match result {
                    Ok((data, image)) => this.note_body_input.update(cx, |input, cx| {
                        input.insert_image(data, image, window, cx);
                        window.focus(&input.focus_handle(cx), cx);
                    }),
                    Err(e) => this.show_toast(
                        match current_locale() {
                            Locale::ZhCn => format!("插入图片失败：{e}"),
                            Locale::EnUs => format!("Failed to insert image: {e}"),
                        },
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    pub(super) fn load_note_images(&self, cx: &mut Context<Self>) {
        let ids = self.note_body_input.read(cx).missing_note_images();
        if ids.is_empty() {
            return;
        }
        let client = self.cloud_session(cx);
        let generation = self.note_load_generation;
        cx.spawn(async move |this, cx| {
            for id in ids {
                if !client.is_current() {
                    break;
                }
                let result = match client.get_note_image(id.to_string()).await {
                    Ok(encoded) => Ok(cx
                        .background_spawn(async move { preview(&STANDARD.decode(encoded)?) })
                        .await
                        .ok()),
                    Err(err) => Err(err),
                };
                let current = this.update(cx, |this, cx| {
                    if !this.accept_cloud_result(&client, &result, cx)
                        || !this.editor_available(cx)
                        || this.note_load_generation != generation
                    {
                        return false;
                    }
                    if let Ok(Some(image)) = result {
                        this.note_body_input
                            .update(cx, |input, cx| input.cache_note_image(id, image, cx));
                    }
                    true
                });
                if !matches!(current, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }
}
