//! YouTube → MP3: paste a link, the server converts it, the browser downloads it.

use crate::api;
use crate::studio::Lcd;
use dioxus::prelude::*;

#[component]
pub fn Youtube() -> Element {
    let tools = use_resource(|| async { api::youtube_tools().await });
    let mut url = use_signal(String::new);
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let mut done = use_signal(|| None::<musik_shared::YoutubeResp>);

    let mut convert = move || {
        if busy() || url().trim().is_empty() {
            return;
        }
        busy.set(true);
        error.set(None);
        done.set(None);
        let u = url();
        spawn(async move {
            match api::youtube_convert(u).await {
                Ok(r) => {
                    // Start the download right away (the server sends it as an attachment).
                    if let Some(w) = web_sys::window() {
                        let _ = w.location().set_href(&r.download_url);
                    }
                    done.set(Some(r));
                }
                Err(e) => error.set(Some(e.message)),
            }
            busy.set(false);
        });
    };

    let missing = match &*tools.read() {
        Some(Ok(t)) if t.yt_dlp.is_none() || !t.ffmpeg => {
            let mut what = Vec::new();
            if t.yt_dlp.is_none() {
                what.push("yt-dlp");
            }
            if !t.ffmpeg {
                what.push("ffmpeg");
            }
            Some(what.join(" and "))
        }
        _ => None,
    };

    rsx! {
        document::Title { "YouTube → MP3 · Musik Faktory" }
        div { class: "panel",
            div { class: "panel-head", span { class: "title", "YouTube → MP3" } }
            div { class: "panel-body stack",
                p { "Paste a YouTube link and get the sound as an MP3 file. It doesn't use any music budget." }
                if let Some(m) = missing {
                    div { class: "banner warn", "This server is missing {m}, so converting won't work yet. A parent can install it (see the README)." }
                }
                div { class: "row",
                    input {
                        class: "big-input",
                        r#type: "url",
                        placeholder: "https://www.youtube.com/watch?v=…",
                        value: "{url}",
                        oninput: move |e| url.set(e.value()),
                        onkeydown: move |e| if e.key() == Key::Enter { convert() },
                    }
                    button {
                        class: "btn primary big",
                        disabled: busy() || url().trim().is_empty(),
                        onclick: move |_| convert(),
                        if busy() { "Converting…" } else { "⬇ Get MP3" }
                    }
                }
                if busy() {
                    div { class: "making",
                        div { class: "eq", for i in 0..7 { i { key: "{i}" } } }
                        p { class: "muted", "Downloading and converting… this can take a minute or two for long videos." }
                    }
                }
                if let Some(e) = error() {
                    div { class: "banner error", "{e}" }
                }
                if let Some(r) = done() {
                    div { class: "row",
                        Lcd { label: "FILE", value: r.filename.clone() }
                        Lcd { label: "SIZE", value: format!("{:.1} MB", r.size_bytes as f64 / 1_048_576.0) }
                    }
                    p { class: "small",
                        "Your download should start by itself. If it doesn't, "
                        a { href: "{r.download_url}", "click here" }
                        " (the link works once, for 15 minutes)."
                    }
                }
                p { class: "hint",
                    "Only download things you're allowed to: your own videos, or music whose creator allows it (e.g. Creative Commons). "
                    "Downloading other people's videos is against YouTube's rules."
                }
            }
        }
    }
}
