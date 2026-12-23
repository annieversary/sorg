//! `sorg snapshot <url>`: saves a tweet or bluesky post, with its media, into
//! `<static>/posts/` so pages can render it without depending on the original.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use color_eyre::{
    eyre::{bail, eyre, Context},
    Result,
};
use serde::Serialize;
use serde_json::Value;

const USER_AGENT: &str = "sorg-snapshot";
/// Highest video bitrate to save from twitter, to keep the repo a sane size
const MAX_VIDEO_BITRATE: u64 = 2_500_000;

#[derive(Serialize, Debug, Default)]
pub struct Post {
    platform: &'static str,
    url: String,
    /// The quoted post was deleted or is otherwise not visible
    unavailable: bool,
    author: Option<Author>,
    created_at: Option<String>,
    date: Option<String>,
    html: String,
    media: Vec<Media>,
    link: Option<LinkCard>,
    quote: Option<Box<Post>>,
    snapshot_at: Option<String>,
}

#[derive(Serialize, Debug)]
struct Author {
    name: String,
    handle: String,
    url: String,
    avatar: Option<String>,
}

#[derive(Serialize, Debug)]
struct Media {
    /// `image`, `video` or `gif`
    kind: &'static str,
    src: String,
    poster: Option<String>,
    alt: String,
    width: Option<u64>,
    height: Option<u64>,
}

#[derive(Serialize, Debug)]
struct LinkCard {
    url: String,
    title: String,
    description: String,
    domain: String,
    image: Option<String>,
}

enum Target {
    Twitter { id: String },
    Bsky { actor: String, rkey: String },
}

fn parse_url(url: &str) -> Result<Target> {
    let parsed = url::Url::parse(url).with_context(|| format!("invalid url {url}"))?;
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.");
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(Iterator::collect)
        .unwrap_or_default();

    match (host, segments.as_slice()) {
        ("twitter.com" | "x.com" | "mobile.twitter.com", [_, "status", id, ..])
            if id.chars().all(|c| c.is_ascii_digit()) =>
        {
            Ok(Target::Twitter { id: id.to_string() })
        }
        ("bsky.app", ["profile", actor, "post", rkey, ..]) => Ok(Target::Bsky {
            actor: actor.to_string(),
            rkey: rkey.to_string(),
        }),
        _ => Err(eyre!("not a tweet or bluesky post url: {url}")),
    }
}

type Fetcher = Box<dyn Fn(&Assets) -> Result<Post>>;

/// Where a post is saved and how pages refer to it
struct Plan {
    /// Folder inside `<static>/posts/`
    relative: String,
    index_keys: Vec<String>,
    macro_call: String,
    fetch: Fetcher,
}

fn plan(url: &str) -> Result<Plan> {
    Ok(match parse_url(url)? {
        Target::Twitter { id } => Plan {
            relative: format!("twitter/{id}"),
            index_keys: vec![format!("twitter:{id}")],
            macro_call: format!("{{{{{{tweet({id})}}}}}}"),
            fetch: Box::new(move |assets| twitter::fetch(&id, assets)),
        },
        Target::Bsky { actor, rkey } => {
            let did = bsky::resolve_did(&actor)?;
            let mut index_keys = vec![format!("bsky:{did}/{rkey}")];
            if actor != did {
                index_keys.push(format!("bsky:{}/{rkey}", actor.to_lowercase()));
            }
            Plan {
                relative: format!("bsky/{}/{rkey}", did.replace(':', "_")),
                index_keys,
                macro_call: format!("{{{{{{bsky({did}, {rkey})}}}}}}"),
                fetch: Box::new(move |assets| bsky::fetch(&did, &rkey, assets)),
            }
        }
    })
}

pub fn run(static_folder: &Path, url: &str, force: bool) -> Result<()> {
    let posts_folder = static_folder.join("posts");
    let Plan {
        relative,
        mut index_keys,
        macro_call,
        fetch,
    } = plan(url)?;

    let folder = posts_folder.join(&relative);
    let web_path = format!("/posts/{relative}");

    if folder.join("post.json").exists() && !force {
        println!(
            "already snapshotted in {}, pass --force to refetch",
            folder.display()
        );
        println!("{macro_call}");
        return Ok(());
    }

    // fetch into a temporary folder so a failed refetch keeps the old snapshot
    let tmp = folder.with_extension("tmp");
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    fs::create_dir_all(&tmp)?;

    let assets = Assets {
        folder: tmp.clone(),
        web_path: web_path.clone(),
        prefix: String::new(),
    };
    let mut post = match fetch(&assets) {
        Ok(post) => post,
        Err(err) => {
            let _ = fs::remove_dir_all(&tmp);
            return Err(err);
        }
    };
    post.snapshot_at = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));

    fs::write(tmp.join("post.json"), serde_json::to_string_pretty(&post)?)?;
    if folder.exists() {
        fs::remove_dir_all(&folder)?;
    }
    fs::rename(&tmp, &folder)?;

    // the handle at snapshot time, so links using it keep finding the post
    if let (Target::Bsky { rkey, .. }, Some(author)) = (parse_url(url)?, &post.author) {
        index_keys.push(format!("bsky:{}/{rkey}", author.handle.to_lowercase()));
    }
    update_index(&posts_folder, &index_keys, &format!("{web_path}/post.json"))?;

    println!("saved to {}", folder.display());
    println!("{macro_call}");
    Ok(())
}

/// `posts/index.json` maps post keys to their json, so scripts can find snapshots from post urls
fn update_index(posts_folder: &Path, keys: &[String], json_path: &str) -> Result<()> {
    let index_path = posts_folder.join("index.json");
    let mut index: BTreeMap<String, String> = match fs::read_to_string(&index_path) {
        Ok(s) => serde_json::from_str(&s).context("posts/index.json is not valid json")?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e.into()),
    };
    for key in keys {
        index.insert(key.clone(), json_path.to_string());
    }
    fs::write(index_path, serde_json::to_string_pretty(&index)? + "\n")?;
    Ok(())
}

struct Assets {
    folder: PathBuf,
    web_path: String,
    prefix: String,
}

impl Assets {
    fn quoted(&self) -> Self {
        Self {
            folder: self.folder.clone(),
            web_path: self.web_path.clone(),
            prefix: format!("{}quote-", self.prefix),
        }
    }

    /// Downloads `url` as `{prefix}{name}.{ext}` and returns its path on the site
    fn save(&self, url: &str, name: &str) -> Result<String> {
        let response = get(url)?;
        let ext = extension(response.content_type(), url);
        let file_name = format!("{}{name}.{ext}", self.prefix);
        let mut file = fs::File::create(self.folder.join(&file_name))?;
        io::copy(&mut response.into_reader(), &mut file)
            .with_context(|| format!("downloading {url}"))?;
        Ok(format!("{}/{file_name}", self.web_path))
    }

    fn save_optional(&self, url: Option<&str>, name: &str) -> Result<Option<String>> {
        url.filter(|u| !u.is_empty())
            .map(|u| self.save(u, name))
            .transpose()
    }
}

fn get(url: &str) -> Result<ureq::Response> {
    ureq::get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| eyre!("GET {url}: {e}"))
}

fn get_json(url: &str) -> Result<Value> {
    get(url)?
        .into_json()
        .with_context(|| format!("parsing json from {url}"))
}

fn extension(content_type: &str, url: &str) -> String {
    let from_type = match content_type {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "video/mp4" => Some("mp4"),
        "video/quicktime" => Some("mov"),
        "video/webm" => Some("webm"),
        _ => None,
    };
    if let Some(ext) = from_type {
        return ext.to_string();
    }
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            let last = u.path_segments()?.next_back()?.to_string();
            let (_, ext) = last.rsplit_once('.')?;
            (!ext.is_empty() && ext.len() <= 4 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
                .then(|| ext.to_lowercase())
        })
        .unwrap_or_else(|| "bin".to_string())
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' => out.push_str("<br>"),
            c => out.push(c),
        }
    }
    out
}

fn link(href: &str, text: &str) -> String {
    format!(
        r#"<a href="{}" target="_blank" rel="noopener">{}</a>"#,
        escape(href),
        escape(text)
    )
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

/// A replaced region of post text: `start..end` becomes `html`
#[derive(Debug)]
struct Span {
    start: usize,
    end: usize,
    html: String,
}

/// Escapes `text`, swapping in the html of each span. Spans index into `text` with `index`,
/// and ones overlapping an earlier span are dropped.
fn render_spans(text: &str, mut spans: Vec<Span>, unescape_entities: bool) -> String {
    spans.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    let plain = |s: &str| {
        if unescape_entities {
            escape(
                &s.replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&"),
            )
        } else {
            escape(s)
        }
    };

    let mut out = String::new();
    let mut cursor = 0;
    for span in spans {
        if span.start < cursor || span.end > text.len() {
            continue;
        }
        out.push_str(&plain(&text[cursor..span.start]));
        out.push_str(&span.html);
        cursor = span.end;
    }
    out.push_str(&plain(&text[cursor..]));
    out.trim().trim_end_matches("<br>").trim().to_string()
}

mod twitter {
    use super::*;

    pub fn fetch(id: &str, assets: &Assets) -> Result<Post> {
        let json = get_json(&format!("https://api.fxtwitter.com/status/{id}"))?;
        if json["code"].as_u64() != Some(200) {
            bail!("couldn't fetch tweet {id}: {}", str_of(&json, "message"));
        }
        to_post(&json["tweet"], assets, true)
    }

    fn to_post(tweet: &Value, assets: &Assets, with_quote: bool) -> Result<Post> {
        let author = &tweet["author"];
        let screen_name = str_of(author, "screen_name");

        let created_at = tweet["created_timestamp"]
            .as_i64()
            .and_then(|t| chrono::NaiveDateTime::from_timestamp_opt(t, 0))
            .map(|t| chrono::DateTime::<chrono::Utc>::from_utc(t, chrono::Utc));

        let mut media = vec![];
        if let Some(all) = tweet["media"]["all"].as_array() {
            for (i, m) in all.iter().enumerate() {
                let name = format!("media-{}", i + 1);
                let alt = str_of(m, "altText").to_string();
                let (width, height) = (m["width"].as_u64(), m["height"].as_u64());
                match str_of(m, "type") {
                    "photo" => media.push(Media {
                        kind: "image",
                        src: assets.save(str_of(m, "url"), &name)?,
                        poster: None,
                        alt,
                        width,
                        height,
                    }),
                    kind @ ("video" | "gif") => media.push(Media {
                        kind: if kind == "gif" { "gif" } else { "video" },
                        src: assets.save(&video_url(m)?, &name)?,
                        poster: assets.save_optional(
                            m["thumbnail_url"].as_str(),
                            &format!("{name}-poster"),
                        )?,
                        alt,
                        width,
                        height,
                    }),
                    _ => {}
                }
            }
        }

        let card = &tweet["card"];
        let link = match card["url"].as_str() {
            Some(url) if card["title"].is_string() => Some(LinkCard {
                url: url.to_string(),
                title: str_of(card, "title").to_string(),
                description: str_of(card, "description").to_string(),
                domain: str_of(card, "domain").to_string(),
                image: assets.save_optional(card["image"]["url"].as_str(), "link")?,
            }),
            _ => None,
        };

        let quote = match &tweet["quote"] {
            q if with_quote && q.is_object() => {
                Some(Box::new(to_post(q, &assets.quoted(), false)?))
            }
            _ => None,
        };

        Ok(Post {
            platform: "twitter",
            url: str_of(tweet, "url").to_string(),
            unavailable: false,
            author: Some(Author {
                name: str_of(author, "name").to_string(),
                handle: screen_name.to_string(),
                url: format!("https://x.com/{screen_name}"),
                avatar: assets.save_optional(author["avatar_url"].as_str(), "avatar")?,
            }),
            created_at: created_at.map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            date: created_at.map(|d| d.format("%Y-%m-%d").to_string()),
            html: html(tweet),
            media,
            link,
            quote,
            snapshot_at: None,
        })
    }

    /// Highest quality mp4 under [`MAX_VIDEO_BITRATE`], or the smallest one if all are over
    fn video_url(media: &Value) -> Result<String> {
        let mut mp4s: Vec<(u64, &str)> = media["variants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| str_of(v, "content_type") == "video/mp4")
            .map(|v| (v["bitrate"].as_u64().unwrap_or(0), str_of(v, "url")))
            .collect();
        mp4s.sort();
        mp4s.iter()
            .rev()
            .find(|(bitrate, _)| *bitrate <= MAX_VIDEO_BITRATE)
            .or(mp4s.first())
            .map(|(_, url)| url.to_string())
            .or_else(|| media["url"].as_str().map(ToString::to_string))
            .ok_or_else(|| eyre!("no mp4 found for video"))
    }

    /// Facet indices are in chars, but aren't always right (long tweets), so each facet is
    /// checked against the text it should cover and searched for if it doesn't match
    pub(super) fn html(tweet: &Value) -> String {
        let raw = &tweet["raw_text"];
        let text = raw["text"]
            .as_str()
            .unwrap_or_else(|| str_of(tweet, "text"));
        // mentions can differ in case from the account's name; ascii lowercasing keeps byte offsets
        let lower = text.to_ascii_lowercase();
        let byte_of: Vec<usize> = text
            .char_indices()
            .map(|(i, _)| i)
            .chain([text.len()])
            .collect();

        let mut spans: Vec<Span> = vec![];
        let mut search_from = 0;
        for facet in raw["facets"].as_array().into_iter().flatten() {
            let original = str_of(facet, "original");
            let kind = str_of(facet, "type");
            let expected = match kind {
                "media" | "url" => original.to_string(),
                "hashtag" => format!("#{original}"),
                "mention" => format!("@{original}"),
                _ => continue,
            }
            .to_ascii_lowercase();
            if expected.len() <= 1 {
                continue;
            }

            let indexed = facet["indices"].as_array().and_then(|i| {
                let start = *byte_of.get(i.first()?.as_u64()? as usize)?;
                let end = *byte_of.get(i.get(1)?.as_u64()? as usize)?;
                (lower.get(start..end) == Some(expected.as_str())).then_some(start)
            });
            let Some(start) = indexed.or_else(|| {
                lower
                    .get(search_from..)?
                    .find(&expected)
                    .map(|i| i + search_from)
                    .or_else(|| lower.find(&expected))
            }) else {
                continue;
            };
            let end = start + expected.len();
            search_from = end;

            // the same media link is listed once per attachment
            if spans.iter().any(|s| s.start == start) {
                continue;
            }

            let shown = &text[start..end];
            let html = match kind {
                "media" => String::new(),
                "url" => {
                    let href = facet["replacement"].as_str().unwrap_or(original);
                    link(href, facet["display"].as_str().unwrap_or(href))
                }
                "hashtag" => link(&format!("https://x.com/hashtag/{}", &shown[1..]), shown),
                _ => link(&format!("https://x.com/{}", &shown[1..]), shown),
            };
            spans.push(Span { start, end, html });
        }

        render_spans(text, spans, true)
    }
}

mod bsky {
    use super::*;

    const API: &str = "https://public.api.bsky.app/xrpc";

    pub fn resolve_did(actor: &str) -> Result<String> {
        if actor.starts_with("did:") {
            return Ok(actor.to_string());
        }
        let json = get_json(&format!(
            "{API}/com.atproto.identity.resolveHandle?handle={actor}"
        ))?;
        json["did"]
            .as_str()
            .map(ToString::to_string)
            .ok_or_else(|| eyre!("couldn't resolve handle {actor}"))
    }

    pub fn fetch(did: &str, rkey: &str, assets: &Assets) -> Result<Post> {
        let uri = format!("at://{did}/app.bsky.feed.post/{rkey}");
        let json = get_json(&format!("{API}/app.bsky.feed.getPosts?uris={uri}"))?;
        let Some(post) = json["posts"].get(0) else {
            bail!("bluesky post {uri} not found");
        };
        let mut snapshot = to_post(
            &post["author"],
            &post["record"],
            post.get("embed"),
            assets,
            true,
        )?;
        snapshot.url = post_url(&post["author"], &uri);
        Ok(snapshot)
    }

    fn post_url(author: &Value, uri: &str) -> String {
        let rkey = uri.rsplit('/').next().unwrap_or_default();
        format!(
            "https://bsky.app/profile/{}/post/{rkey}",
            str_of(author, "did")
        )
    }

    fn to_post(
        author: &Value,
        record: &Value,
        embed: Option<&Value>,
        assets: &Assets,
        with_quote: bool,
    ) -> Result<Post> {
        let handle = str_of(author, "handle");
        let name = author["displayName"]
            .as_str()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(handle);
        let did = str_of(author, "did");
        let created_at = str_of(record, "createdAt");

        let mut post = Post {
            platform: "bsky",
            author: Some(Author {
                name: name.to_string(),
                handle: handle.to_string(),
                url: format!("https://bsky.app/profile/{did}"),
                avatar: assets.save_optional(author["avatar"].as_str(), "avatar")?,
            }),
            created_at: Some(created_at.to_string()),
            date: created_at.get(..10).map(ToString::to_string),
            html: html(record),
            ..Default::default()
        };

        if let Some(embed) = embed {
            add_embed(&mut post, did, embed, assets, with_quote)?;
        }
        Ok(post)
    }

    fn add_embed(
        post: &mut Post,
        did: &str,
        embed: &Value,
        assets: &Assets,
        with_quote: bool,
    ) -> Result<()> {
        match str_of(embed, "$type") {
            "app.bsky.embed.images#view" => {
                for (i, image) in embed["images"].as_array().into_iter().flatten().enumerate() {
                    post.media.push(Media {
                        kind: "image",
                        src: assets.save(str_of(image, "fullsize"), &format!("media-{}", i + 1))?,
                        poster: None,
                        alt: str_of(image, "alt").to_string(),
                        width: image["aspectRatio"]["width"].as_u64(),
                        height: image["aspectRatio"]["height"].as_u64(),
                    });
                }
            }
            "app.bsky.embed.video#view" => {
                let n = post.media.len() + 1;
                post.media.push(Media {
                    kind: "video",
                    src: assets
                        .save(&blob_url(did, str_of(embed, "cid"))?, &format!("media-{n}"))?,
                    poster: assets
                        .save_optional(embed["thumbnail"].as_str(), &format!("media-{n}-poster"))?,
                    alt: str_of(embed, "alt").to_string(),
                    width: embed["aspectRatio"]["width"].as_u64(),
                    height: embed["aspectRatio"]["height"].as_u64(),
                });
            }
            "app.bsky.embed.external#view" => {
                let external = &embed["external"];
                let url = str_of(external, "uri");
                post.link = Some(LinkCard {
                    url: url.to_string(),
                    title: str_of(external, "title").to_string(),
                    description: str_of(external, "description").to_string(),
                    domain: url::Url::parse(url)
                        .ok()
                        .and_then(|u| {
                            u.host_str()
                                .map(|h| h.trim_start_matches("www.").to_string())
                        })
                        .unwrap_or_default(),
                    image: assets.save_optional(external["thumb"].as_str(), "link")?,
                });
            }
            "app.bsky.embed.record#view" if with_quote => {
                post.quote = quote(&embed["record"], assets)?.map(Box::new);
            }
            "app.bsky.embed.recordWithMedia#view" => {
                add_embed(post, did, &embed["media"], assets, with_quote)?;
                if with_quote {
                    post.quote = quote(&embed["record"]["record"], assets)?.map(Box::new);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn quote(record: &Value, assets: &Assets) -> Result<Option<Post>> {
        let uri = str_of(record, "uri");
        match str_of(record, "$type") {
            "app.bsky.embed.record#viewRecord" => {
                let author = &record["author"];
                let mut post = to_post(
                    author,
                    &record["value"],
                    record["embeds"].get(0),
                    &assets.quoted(),
                    false,
                )?;
                post.url = post_url(author, uri);
                Ok(Some(post))
            }
            "app.bsky.embed.record#viewNotFound"
            | "app.bsky.embed.record#viewBlocked"
            | "app.bsky.embed.record#viewDetached" => {
                let mut parts = uri.trim_start_matches("at://").split('/');
                let (did, rkey) = (
                    parts.next().unwrap_or_default(),
                    parts.nth(1).unwrap_or_default(),
                );
                Ok(Some(Post {
                    platform: "bsky",
                    url: format!("https://bsky.app/profile/{did}/post/{rkey}"),
                    unavailable: true,
                    ..Default::default()
                }))
            }
            // feeds, lists, starter packs
            _ => Ok(None),
        }
    }

    /// Videos are only served as HLS by the appview, so the original upload is fetched from the PDS
    fn blob_url(did: &str, cid: &str) -> Result<String> {
        let doc = if let Some(host) = did.strip_prefix("did:web:") {
            get_json(&format!("https://{host}/.well-known/did.json"))?
        } else {
            get_json(&format!("https://plc.directory/{did}"))?
        };
        let pds = doc["service"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| str_of(s, "id").ends_with("#atproto_pds"))
            .and_then(|s| s["serviceEndpoint"].as_str())
            .ok_or_else(|| eyre!("no PDS found for {did}"))?;
        Ok(format!(
            "{}/xrpc/com.atproto.sync.getBlob?did={did}&cid={cid}",
            pds.trim_end_matches('/')
        ))
    }

    pub(super) fn html(record: &Value) -> String {
        let text = str_of(record, "text");
        let spans = record["facets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|facet| {
                let start = facet["index"]["byteStart"].as_u64()? as usize;
                let end = facet["index"]["byteEnd"].as_u64()? as usize;
                let shown = text.get(start..end)?;
                let feature = facet["features"].get(0)?;
                let href = match str_of(feature, "$type") {
                    "app.bsky.richtext.facet#link" => str_of(feature, "uri").to_string(),
                    "app.bsky.richtext.facet#mention" => {
                        format!("https://bsky.app/profile/{}", str_of(feature, "did"))
                    }
                    "app.bsky.richtext.facet#tag" => {
                        format!("https://bsky.app/hashtag/{}", str_of(feature, "tag"))
                    }
                    _ => return None,
                };
                Some(Span {
                    start,
                    end,
                    html: link(&href, shown),
                })
            })
            .collect();

        render_spans(text, spans, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_urls() {
        assert!(matches!(
            parse_url("https://x.com/someone/status/123?s=20").unwrap(),
            Target::Twitter { id } if id == "123"
        ));
        assert!(matches!(
            parse_url("https://twitter.com/someone/status/456/photo/1").unwrap(),
            Target::Twitter { id } if id == "456"
        ));
        assert!(matches!(
            parse_url("https://bsky.app/profile/versary.town/post/3lyb2dsz3u222").unwrap(),
            Target::Bsky { actor, rkey } if actor == "versary.town" && rkey == "3lyb2dsz3u222"
        ));
        assert!(parse_url("https://example.com/a/status/1").is_err());
    }

    #[test]
    fn bsky_facets_skip_overlaps() {
        let record = json!({
            "text": "hi @a.b.example ♡ <3 see example.com",
            "facets": [
                { "index": { "byteStart": 3, "byteEnd": 15 }, "features": [{ "$type": "app.bsky.richtext.facet#mention", "did": "did:plc:x" }] },
                { "index": { "byteStart": 8, "byteEnd": 15 }, "features": [{ "$type": "app.bsky.richtext.facet#link", "uri": "https://b.example" }] },
                { "index": { "byteStart": 27, "byteEnd": 38 }, "features": [{ "$type": "app.bsky.richtext.facet#link", "uri": "https://example.com" }] },
            ]
        });
        assert_eq!(
            bsky::html(&record),
            r#"hi <a href="https://bsky.app/profile/did:plc:x" target="_blank" rel="noopener">@a.b.example</a> ♡ &lt;3 see <a href="https://example.com" target="_blank" rel="noopener">example.com</a>"#
        );
    }

    #[test]
    fn twitter_facets_fall_back_to_search() {
        let tweet = json!({
            "raw_text": {
                "text": "café &amp; #tag @bob\nhttps://t.co/abc https://t.co/pic",
                "facets": [
                    { "type": "hashtag", "indices": [11, 15], "original": "tag" },
                    { "type": "mention", "indices": [16, 20], "original": "Bob" },
                    { "type": "url", "indices": [0, 1], "original": "https://t.co/abc", "replacement": "https://example.com/x", "display": "example.com/x" },
                    { "type": "media", "indices": [38, 54], "original": "https://t.co/pic" },
                    { "type": "media", "indices": [38, 54], "original": "https://t.co/pic" },
                ]
            }
        });
        assert_eq!(
            twitter::html(&tweet),
            r#"café &amp; <a href="https://x.com/hashtag/tag" target="_blank" rel="noopener">#tag</a> <a href="https://x.com/bob" target="_blank" rel="noopener">@bob</a><br><a href="https://example.com/x" target="_blank" rel="noopener">example.com/x</a>"#
        );
    }

    #[test]
    fn extension_from_type_or_url() {
        assert_eq!(extension("image/jpeg", "https://a/b"), "jpg");
        assert_eq!(
            extension("application/octet-stream", "https://a/b/c.MP4?x=1"),
            "mp4"
        );
        assert_eq!(extension("", "https://a/b/c"), "bin");
    }
}
