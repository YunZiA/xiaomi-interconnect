//! 虚拟列表与灯箱共用当前授权的预览。滚出视口后不排队补拉，留给下一次绘制决定。

use super::{CloudContentScope, CloudGalleryView};
use crate::application_api::CloudMediaView;
use base64::{engine::general_purpose::STANDARD, Engine};
use gpui::{Context, Image, ImageFormat, ImageSource};
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_PENDING: usize = 4;
const MAX_CACHED: usize = 128;

#[derive(PartialEq, Eq, Hash)]
struct Revision {
    id: String,
    tag: String,
    sha1: String,
    modified_ms: i64,
}

impl From<&CloudMediaView> for Revision {
    fn from(media: &CloudMediaView) -> Self {
        Self {
            id: media.file_id.clone(),
            tag: media.tag.clone(),
            sha1: media.sha1.clone(),
            modified_ms: media.date_modified,
        }
    }
}

struct Preview {
    revision: Revision,
    /// 失败时短暂保留空结果，防止每次重绘都请求同一张损坏的图片。
    image: Option<Arc<Image>>,
    fetched: Instant,
}

#[derive(Default)]
pub(super) struct Thumbnails {
    recent: VecDeque<Preview>,
    pending: HashSet<Revision>,
}

fn decode(encoded: &str) -> Option<Arc<Image>> {
    let bytes = STANDARD.decode(encoded).ok()?;
    let format = match image::guess_format(&bytes).ok()? {
        image::ImageFormat::Png => ImageFormat::Png,
        image::ImageFormat::Jpeg => ImageFormat::Jpeg,
        image::ImageFormat::WebP => ImageFormat::Webp,
        _ => return None,
    };
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

impl Thumbnails {
    fn finish(&mut self, revision: Revision, image: Option<Arc<Image>>) {
        self.pending.remove(&revision);
        self.recent.push_front(Preview {
            revision,
            image,
            fetched: Instant::now(),
        });
        self.recent.truncate(MAX_CACHED);
    }

    fn begin(&mut self, media: &CloudMediaView) -> bool {
        self.pending.len() < MAX_PENDING && self.pending.insert(Revision::from(media))
    }
}

#[test]
fn visible_requests_are_deduplicated_and_bounded_by_revision() {
    let media = |i| CloudMediaView {
        file_id: format!("fixture-{i}"),
        ..Default::default()
    };
    let mut cache = Thumbnails::default();
    assert!(cache.begin(&media(17)));
    assert!(!cache.begin(&media(17)));
    for i in 1..MAX_PENDING {
        assert!(cache.begin(&media(i)));
    }
    assert!(!cache.begin(&media(99)));
    cache.finish(Revision::from(&media(17)), None);
    let mut newer = media(17);
    newer.tag = "new".into();
    assert!(cache.begin(&newer));
    assert!(cache.recent[0].revision != Revision::from(&newer));
    for i in 0..=MAX_CACHED {
        cache.finish(Revision::from(&media(i)), None);
    }
    assert_eq!(cache.recent.len(), MAX_CACHED);
    assert!(cache.recent[0].revision == Revision::from(&media(MAX_CACHED)));
}

#[gpui::test]
fn same_grant_reuses_preview_and_revocation_clears_the_cache(cx: &mut gpui::TestAppContext) {
    use crate::application_api::AppSnapshot;
    use crate::gpui_app::store::{test_support::TestBackend, ViewServices};
    use gpui::AppContext;

    let backend = TestBackend::new();
    let page = cx.new(|cx| {
        let services =
            ViewServices::with_snapshot(backend.client.clone(), AppSnapshot::default(), cx);
        services.update_cloud(cx, false, |snapshot| {
            snapshot.e2ee_enabled = true;
            snapshot.authorization_id = Some(1);
        });
        CloudGalleryView::new(services, cx)
    });
    page.update(cx, |page, cx| {
        let mut media = CloudMediaView {
            file_id: "fixture-media".into(),
            session_thumb: Some(STANDARD.encode(b"\x89PNG\r\n\x1a\n")),
            ..Default::default()
        };
        assert!(page.thumbnail(&media, cx).is_some());
        media.session_thumb = None;
        assert!(page.thumbnail(&media, cx).is_some());
        page.update_cloud(cx, false, |snapshot| snapshot.lock_content());
        assert!(page.thumbnail(&media, cx).is_none());
    });
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.thumbnails.borrow().recent.is_empty());
    });
}

impl CloudGalleryView {
    pub(super) fn thumbnail(
        &self,
        media: &CloudMediaView,
        cx: &mut Context<Self>,
    ) -> Option<ImageSource> {
        if self.content_scope != self.cloud_snapshot(cx).content_scope() {
            return None;
        }
        match self.content_scope {
            CloudContentScope::Locked => return None,
            CloudContentScope::Plain => return media.local_thumb_path.clone().map(Into::into),
            CloudContentScope::Authorized(_) => {}
        }
        let key = Revision::from(media);
        let mut cache = self.thumbnails.borrow_mut();
        if let Some(i) = cache.recent.iter().position(|p| p.revision == key) {
            let entry = cache.recent.remove(i)?;
            if entry.image.is_some() || entry.fetched.elapsed() < Duration::from_secs(30) {
                let image = entry.image.clone();
                cache.recent.push_front(entry);
                return image.map(Into::into);
            }
        }
        if cache.pending.contains(&key) {
            return None;
        }
        if let Some(encoded) = &media.session_thumb {
            let image = decode(encoded);
            cache.finish(key, image.clone());
            return image.map(Into::into);
        }
        let session = self.cloud_session(cx);
        if !session.is_current() || !cache.begin(media) {
            return None;
        }
        cx.spawn(async move |this, cx| {
            let result = session.get_media_thumbnail(key.id.clone()).await;
            let _ = this.update(cx, |this, cx| {
                if !this.accept_cloud_result(&session, &result, cx) {
                    return;
                }
                let image = result.ok().and_then(|s| decode(&s));
                this.thumbnails.get_mut().finish(key, image);
                cx.notify();
            });
        })
        .detach();
        None
    }
}
