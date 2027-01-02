use jcode_agent_runtime::SoftInterruptMessage;
use regex::Regex;
use std::sync::LazyLock;

pub(super) struct Markers(Regex);

impl Markers {
    pub(super) fn get() -> Result<&'static Self, &'static regex::Error> {
        static MARKERS: LazyLock<Result<Markers, regex::Error>> =
            LazyLock::new(|| Regex::new(r"\[(#?image|video) ([1-9][0-9]*)\]").map(Markers));
        MARKERS.as_ref()
    }

    pub(super) fn join_queued_media(
        &self,
        prompts: &[SoftInterruptMessage],
    ) -> (String, Vec<(String, String)>) {
        let Self(pattern) = self;
        let mut content = String::new();
        let mut media = Vec::new();
        let (mut images, mut videos) = (0, 0);
        for (index, prompt) in prompts.iter().enumerate() {
            if index != 0 {
                content.push_str("\n\n");
            }
            if prompt.images.is_empty() {
                content.push_str(&prompt.content);
                continue;
            }
            let (image_base, video_base) = (images, videos);
            let mut slots = Vec::with_capacity(prompt.images.len());
            for (mime, _) in &prompt.images {
                if mime.starts_with("video/") {
                    videos += 1;
                    slots.push(("video", videos));
                } else {
                    images += 1;
                    slots.push(("image", images));
                }
            }
            // Desktop numbers each kind separately. TUI markers use the mixed wire slot.
            let per_kind = pattern.captures_iter(&prompt.content).any(|m| {
                let (_, [kind, digits]) = m.extract();
                let Ok(n) = digits.parse::<usize>() else {
                    return false;
                };
                let count = if kind == "video" {
                    videos - video_base
                } else {
                    images - image_base
                };
                n <= count && (kind == "#image" || slots[n - 1].0 != kind)
            });
            let shifted = pattern.replace_all(&prompt.content, |m: &regex::Captures<'_>| {
                let (marker, [kind, digits]) = m.extract();
                let Ok(n) = digits.parse::<usize>() else {
                    return marker.to_owned();
                };
                let number = match slots.get(n - 1) {
                    Some(&(slot, ordinal)) if !per_kind && kind == slot => ordinal,
                    _ if kind == "video" && n <= videos - video_base => video_base + n,
                    _ if kind != "video" && n <= images - image_base => image_base + n,
                    _ => return marker.to_owned(),
                };
                format!("[{kind} {number}]")
            });
            content.push_str(&shifted);
            media.extend(prompt.images.iter().cloned());
        }
        (content, media)
    }
}
