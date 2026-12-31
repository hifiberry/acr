//! Finished lists, kept until the library changes.
//!
//! A list of ten thousand albums is megabytes of JSON. Building it and, in the
//! reverse proxy, compressing it takes a small device longer than sending it,
//! and the result is the same for everyone until the library changes. So the
//! compressed answer is kept. It is a small part of the size of the list.

use crate::validated::{not_modified, validated, weak_etag, Validated};
use flate2::write::GzEncoder;
use flate2::Compression;
use rocket::request::{FromRequest, Outcome, Request};
use serde::Serialize;
use std::collections::HashMap;
use std::io::BufWriter;
use std::sync::{Arc, Mutex};

/// Part of a key comes from the client, so there has to be an end. Beyond it
/// everything is dropped: that costs building the lists once more.
const MAX_ENTRIES: usize = 64;
const MAX_BYTES: usize = 8 * 1024 * 1024;

struct Entry {
    token: String,
    body: Arc<[u8]>,
}

/// To be managed by Rocket. Without it nothing is kept.
#[derive(Default)]
pub struct ListCache(Mutex<HashMap<String, Entry>>);

impl ListCache {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, key: &str, token: &str) -> Option<Arc<[u8]>> {
        self.entries().get(key).filter(|e| e.token == token).map(|e| e.body.clone())
    }

    fn put(&self, key: String, token: String, body: Arc<[u8]>) {
        let mut entries = self.entries();
        entries.remove(&key);
        let bytes: usize = entries.values().map(|e| e.body.len()).sum();
        if entries.len() >= MAX_ENTRIES || bytes + body.len() > MAX_BYTES {
            entries.clear();
        }
        if body.len() <= MAX_BYTES {
            entries.insert(key, Entry { token, body });
        }
    }
}

/// What a request needs to be answered with a list.
pub struct Lists<'r> {
    cache: Option<&'r ListCache>,
    gzip: bool,
    if_none_match: Option<&'r str>,
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for Lists<'r> {
    type Error = std::convert::Infallible;

    async fn from_request(req: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        Outcome::Success(Lists {
            cache: req.rocket().state::<ListCache>(),
            gzip: req.headers().get("Accept-Encoding").any(takes_gzip),
            if_none_match: req.headers().get_one("If-None-Match"),
        })
    }
}

fn takes_gzip(header: &str) -> bool {
    header.split(',').any(|coding| {
        let mut parts = coding.split(';').map(str::trim);
        let named = parts.next().is_some_and(|name| name.eq_ignore_ascii_case("gzip"));
        let refused = parts.any(|p| p.strip_prefix("q=").is_some_and(|q| q.parse::<f32>().is_ok_and(|q| q == 0.0)));
        named && !refused
    })
}

fn pack(body: &impl Serialize) -> serde_json::Result<Arc<[u8]>> {
    // The fastest level, as nginx uses.
    // JSON is written in pieces of a few bytes, which are slow to compress one
    // by one.
    let mut out = BufWriter::with_capacity(64 * 1024, GzEncoder::new(Vec::new(), Compression::fast()));
    serde_json::to_writer(&mut out, body)?;
    let out = out.into_inner().map_err(|e| serde_json::Error::io(e.into_error()))?;
    Ok(out.finish().map_err(serde_json::Error::io)?.into())
}

impl Lists<'_> {
    /// Answer with what `build` returns, or with what it returned before at the
    /// same `token`, or with a 304.
    ///
    /// `token` has to name everything the list depends on, and has to be read
    /// before `build` reads the data: then a change in between costs one more
    /// request, and never keeps an old list under a new token. Without a token
    /// nothing is kept. `key` tells apart all lists that exist at one token.
    pub fn answer<T: Serialize, E>(
        &self,
        kind: &str,
        key: &[&str],
        token: Option<String>,
        build: impl FnOnce() -> Result<T, E>,
    ) -> Result<Validated<T>, E> {
        if let Some(answer) = not_modified(kind, &token, self.if_none_match) {
            return Ok(answer);
        }
        let (Some(cache), Some(token)) = (self.cache, &token) else {
            return Ok(validated(build()?, kind, token, None));
        };
        let etag = weak_etag(kind, token);
        let key = std::iter::once(&kind).chain(key).copied().collect::<Vec<_>>().join("\n");
        if let Some(body) = cache.get(&key, token) {
            return Ok(Validated::Packed { body, etag, gzip: self.gzip });
        }
        let list = build()?;
        if self.gzip {
            match pack(&list) {
                Ok(body) => {
                    cache.put(key, token.clone(), body.clone());
                    return Ok(Validated::Packed { body, etag, gzip: true });
                }
                Err(e) => log::warn!("cannot compress the list {}: {}", kind, e),
            }
        }
        Ok(validated(list, kind, Some(token.clone()), None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rocket::http::{Header, Status};
    use rocket::local::blocking::Client;
    use std::io::Read;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// How often the list was built, and the library's version.
    #[derive(Default)]
    struct Source(AtomicUsize, AtomicUsize);

    #[rocket::get("/list/<name>")]
    fn list(name: &str, lists: Lists<'_>, source: &rocket::State<Source>) -> Result<Validated<Vec<String>>, Status> {
        let version = source.1.load(Ordering::SeqCst);
        lists.answer("list", &[name], Some(version.to_string()), || {
            source.0.fetch_add(1, Ordering::SeqCst);
            if name == "broken" { Err(Status::ServiceUnavailable) } else { Ok(vec![name.to_string(), version.to_string()]) }
        })
    }

    #[rocket::get("/unversioned")]
    fn unversioned(lists: Lists<'_>, source: &rocket::State<Source>) -> Result<Validated<usize>, Status> {
        lists.answer("list", &[], None, || Ok(source.0.fetch_add(1, Ordering::SeqCst)))
    }

    fn client() -> Client {
        let rocket = rocket::build()
            .manage(Source::default())
            .manage(ListCache::default())
            .mount("/", rocket::routes![list, unversioned]);
        Client::tracked(rocket).unwrap()
    }

    fn built(client: &Client) -> usize {
        client.rocket().state::<Source>().unwrap().0.load(Ordering::SeqCst)
    }

    fn unpack(data: &[u8]) -> String {
        let mut text = String::new();
        flate2::read::GzDecoder::new(data).read_to_string(&mut text).unwrap();
        text
    }

    /// The text, whether it came compressed.
    fn get(client: &Client, path: &str, coding: &str) -> (String, bool) {
        let answer = client.get(path.to_string()).header(Header::new("Accept-Encoding", coding.to_string())).dispatch();
        assert_eq!(answer.status(), Status::Ok);
        assert_eq!(answer.content_type(), Some(rocket::http::ContentType::JSON));
        let vary: Vec<_> = answer.headers().get("Vary").collect();
        assert!(vary.contains(&"X-Forwarded-Prefix") && vary.contains(&"Accept-Encoding"), "{vary:?}");
        let packed = answer.headers().get_one("Content-Encoding") == Some("gzip");
        let data = answer.into_bytes().unwrap();
        (if packed { unpack(&data) } else { String::from_utf8(data).unwrap() }, packed)
    }

    #[test]
    fn a_list_is_built_once_per_version() {
        let c = client();
        for _ in 0..3 {
            assert_eq!(get(&c, "/list/a", "gzip, br"), (r#"["a","0"]"#.into(), true));
        }
        assert_eq!(built(&c), 1);
        c.rocket().state::<Source>().unwrap().1.store(1, Ordering::SeqCst);
        assert_eq!(get(&c, "/list/a", "gzip").0, r#"["a","1"]"#);
        assert_eq!(built(&c), 2);
    }

    #[test]
    fn lists_are_told_apart() {
        let c = client();
        assert_eq!(get(&c, "/list/a", "gzip").0, r#"["a","0"]"#);
        assert_eq!(get(&c, "/list/b", "gzip").0, r#"["b","0"]"#);
        assert_eq!(get(&c, "/list/a", "gzip").0, r#"["a","0"]"#);
        assert_eq!(built(&c), 2);
    }

    #[test]
    fn who_does_not_take_gzip_gets_plain_text() {
        let c = client();
        for coding in ["identity", "gzip;q=0", "br"] {
            assert_eq!(get(&c, "/list/a", coding), (r#"["a","0"]"#.into(), false), "{coding}");
        }
        assert_eq!(built(&c), 3);
        // Also from what was kept for somebody else.
        get(&c, "/list/a", "gzip");
        assert_eq!(get(&c, "/list/a", "identity"), (r#"["a","0"]"#.into(), false));
        assert_eq!(built(&c), 4);
    }

    #[test]
    fn a_known_list_is_not_sent_or_built() {
        let c = client();
        let answer = c.get("/list/a").header(Header::new("If-None-Match", "W/\"list-0\"")).dispatch();
        assert_eq!(answer.status(), Status::NotModified);
        assert_eq!(answer.headers().get("Vary").collect::<Vec<_>>(), ["X-Forwarded-Prefix", "Accept-Encoding"]);
        assert_eq!(built(&c), 0);
    }

    #[test]
    fn failures_and_lists_without_a_version_are_not_kept() {
        let c = client();
        for _ in 0..2 {
            let answer = c.get("/list/broken").header(Header::new("Accept-Encoding", "gzip")).dispatch();
            assert_eq!(answer.status(), Status::ServiceUnavailable);
        }
        assert_eq!(built(&c), 2);
        assert_eq!(get(&c, "/unversioned", "gzip").0, "2");
        assert_eq!(get(&c, "/unversioned", "gzip").0, "3");
    }

    #[test]
    fn the_cache_does_not_grow_without_end() {
        let cache = ListCache::default();
        for i in 0..1000 {
            cache.put(i.to_string(), "0".into(), vec![0; 100].into());
        }
        assert!(cache.entries().len() <= MAX_ENTRIES);
        for i in 0..20 {
            cache.put(i.to_string(), "0".into(), vec![0; MAX_BYTES / 4].into());
        }
        assert!(cache.entries().values().map(|e| e.body.len()).sum::<usize>() <= MAX_BYTES);
        cache.put("big".into(), "0".into(), vec![0; MAX_BYTES + 1].into());
        assert!(cache.get("big", "0").is_none());
    }
}
