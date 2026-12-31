//! The library of ampd, asked for what is needed when it is needed.
//!
//! ampd speaks the MPD protocol, and additionally offers its library over HTTP
//! on the same device. Loading the library over the MPD protocol keeps every
//! album, artist and track in this process as well, which for a library of
//! 200,000 songs is more memory than ampd itself takes. Here nothing is kept:
//! each question becomes a request, and what comes back is dropped with the
//! answer.
//!
//! What enrichment finds out is stored by ampd too, so it is still there after
//! a restart.

use std::io::BufReader;
use std::time::Duration;

use acr_types::enrichment::{Applied, EnrichmentBatch, EnrichmentError};
use log::warn;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::Deserialize;

use super::libraryloader::MPDLibraryLoader;
use crate::data::{Album, Artist, ArtistMeta, Identifier, LibraryError, Track};
use crate::helpers::genre_cleanup::clean_genres_global;

/// Where ampd offers its library. It listens on this device only.
pub const ADDRESS: &str = "http://127.0.0.1:6601";
/// For a list of ten thousands of albums on a slow device.
const TIMEOUT: Duration = Duration::from_secs(60);
/// For the few numbers that tell whether ampd is there and what it has.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT: Duration = Duration::from_secs(3);
/// No cover is larger. Whatever is would only cost memory.
const MAX_IMAGE: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
pub struct Status {
    pub albums: usize,
    pub artists: usize,
    pub tracks: usize,
    pub version: String,
    pub generation: String,
}

/// What ampd's scan does and how far it is.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Scan {
    pub running: bool,
    pub files_found: usize,
    /// All folders are looked through; `files_found` is final.
    pub counted: bool,
    pub to_read: usize,
    pub read: usize,
    /// None while it is not known how many files there are.
    pub percent: Option<f32>,
    pub remaining_s: Option<u64>,
    pub folder: Option<String>,
    pub song: Option<ScanSong>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ScanSong {
    pub path: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
}

impl Scan {
    /// Files that need nothing more.
    pub fn done(&self) -> usize {
        self.files_found.saturating_sub(self.to_read.saturating_sub(self.read))
    }

    /// One line for the list of background jobs.
    pub fn describe(&self) -> String {
        let mut text = if self.counted {
            format!("Reading tags, {} of {} files", self.read, self.to_read)
        } else {
            format!("Looking for music, {} files found", self.files_found)
        };
        if let Some(s) = self.remaining_s {
            text += &match s.div_ceil(60) {
                m @ 0..=90 => format!(", about {m} min left"),
                m => format!(", about {:.1} h left", m as f64 / 60.0),
            };
        }
        let now = match &self.song {
            Some(song) if self.counted => {
                let names: Vec<&str> = [&song.artist, &song.album, &song.title].into_iter().flatten().map(String::as_str).collect();
                Some(if names.is_empty() { song.path.clone() } else { names.join(" - ") })
            }
            _ => self.folder.clone().filter(|f| !f.is_empty()),
        };
        if let Some(now) = now {
            text += &format!(": {now}");
        }
        text
    }
}

#[derive(Deserialize)]
struct AlbumEntry {
    id: String,
    name: String,
    artists: Vec<String>,
    album_artist: String,
    date: Option<String>,
    genres: Vec<String>,
    track_count: usize,
    #[serde(default)]
    tracks: Vec<TrackEntry>,
}

#[derive(Deserialize)]
struct TrackEntry {
    path: String,
    title: Option<String>,
    artists: Vec<String>,
    album_id: Option<String>,
    track: Option<u32>,
    disc: Option<u32>,
}

#[derive(Deserialize)]
struct ArtistEntry {
    id: String,
    name: String,
    is_multi: bool,
    album_count: usize,
    metadata: Option<ArtistMeta>,
}

#[derive(Deserialize)]
struct Albums {
    albums: Vec<AlbumEntry>,
}
#[derive(Deserialize)]
struct Artists {
    artists: Vec<ArtistEntry>,
}
#[derive(Deserialize)]
struct Tracks {
    tracks: Vec<TrackEntry>,
}
#[derive(Deserialize)]
struct Genres {
    genres: Vec<Genre>,
}
#[derive(Deserialize)]
struct Genre {
    name: String,
}

fn id(text: &str) -> Identifier {
    text.parse().map_or_else(|_| Identifier::String(text.to_string()), Identifier::Numeric)
}

fn album(entry: AlbumEntry) -> Album {
    // The same words the MPD protocol path uses for an album without artist.
    let artists = if entry.artists.is_empty() { vec!["Unknown Artist".to_string()] } else { entry.artists };
    let flat = if entry.album_artist.is_empty() { artists[0].clone() } else { entry.album_artist };
    let tracks = entry.tracks.into_iter().map(|t| track(t, &flat)).collect();
    Album {
        id: id(&entry.id),
        name: entry.name,
        artists: std::sync::Arc::new(Mutex::new(artists)),
        artists_flat: Some(flat),
        release_date: entry.date.as_deref().and_then(MPDLibraryLoader::parse_release_date),
        tracks: std::sync::Arc::new(Mutex::new(tracks)),
        tracks_count: Some(entry.track_count),
        cover_art: None,
        uri: None,
        genres: entry.genres,
    }
}

fn track(entry: TrackEntry, album_artist: &str) -> Track {
    let name = entry.title.unwrap_or_else(|| entry.path.rsplit('/').next().unwrap_or_default().to_string());
    let disc = Some(entry.disc.unwrap_or(1).to_string());
    let number = Some(entry.track.and_then(|n| u16::try_from(n).ok()).unwrap_or(0));
    let track = if entry.artists.is_empty() {
        Track::new(disc, number, name)
    } else {
        // ampd joins an album's artists with "; ", and a track shows its own
        // only if they are others.
        let same = entry.artists.join("; ") == album_artist;
        let artist = if same { album_artist.to_string() } else { entry.artists.join(", ") };
        Track::with_artist(disc, number, name, artist, Some(album_artist))
    };
    track.with_uri(entry.path)
}

fn artist(entry: ArtistEntry) -> (Artist, usize) {
    let artist = Artist { id: id(&entry.id), name: entry.name, is_multi: entry.is_multi, metadata: entry.metadata };
    (artist, entry.album_count)
}

#[derive(Debug)]
enum Failure {
    /// Nobody listens there.
    Nobody,
    NotFound,
    /// Whatever answers there is not ampd.
    Stranger(String),
    Other(String),
}

impl From<Failure> for LibraryError {
    fn from(f: Failure) -> Self {
        LibraryError::ConnectionError(match f {
            Failure::Nobody => "ampd does not answer".to_string(),
            Failure::NotFound => "ampd does not know this".to_string(),
            Failure::Stranger(e) | Failure::Other(e) => e,
        })
    }
}

fn failure(e: ureq::Error) -> Failure {
    match e {
        ureq::Error::Status(404, _) => Failure::NotFound,
        ureq::Error::Status(status @ 400..=499, _) => Failure::Stranger(format!("ampd answered {status}")),
        ureq::Error::Status(status, _) => Failure::Other(format!("ampd answered {status}")),
        // Not HTTP at all: a second MPD, for example, greets with its version.
        ureq::Error::Transport(t) if t.kind() == ureq::ErrorKind::BadStatus => Failure::Stranger(t.to_string()),
        ureq::Error::Transport(t) if t.kind() == ureq::ErrorKind::ConnectionFailed => Failure::Nobody,
        ureq::Error::Transport(t) => Failure::Other(t.to_string()),
    }
}

/// An empty answer in place of one that failed: the routes have no way to say
/// more, and the next request may succeed.
fn or_empty<T: Default>(what: &str, result: Result<T, Failure>) -> T {
    result.unwrap_or_else(|e| {
        warn!("ampd: cannot read {}: {}", what, LibraryError::from(e));
        T::default()
    })
}

#[derive(Clone)]
pub struct AmpdLibrary {
    base: String,
    agent: ureq::Agent,
}

impl AmpdLibrary {
    /// ampd's library, if the MPD server at `host` is ampd on this device.
    ///
    /// An error means that something listens there and it is not known what:
    /// it takes too long or reports a failure of its own.
    pub fn find(host: &str, address: &str) -> Result<Option<(Self, Status)>, LibraryError> {
        if !matches!(host, "localhost" | "127.0.0.1" | "::1") {
            return Ok(None);
        }
        Self::find_at(address)
    }

    pub(super) fn find_at(address: &str) -> Result<Option<(Self, Status)>, LibraryError> {
        let agent = ureq::AgentBuilder::new().timeout_connect(CONNECT).timeout(TIMEOUT).build();
        let library = AmpdLibrary { base: address.to_string(), agent };
        match library.get::<Status>("/library", &[]) {
            Ok(status) => Ok(Some((library, status))),
            Err(Failure::Nobody | Failure::NotFound | Failure::Stranger(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    #[cfg(test)]
    pub(super) fn at(mut self, address: &str) -> Self {
        self.base = address.to_string();
        self
    }

    fn call(&self, path: &str, query: &[(&str, &str)]) -> Result<ureq::Response, Failure> {
        let mut request = self.agent.get(&format!("{}{}", self.base, path));
        if path == "/library" || path == "/library/scan" {
            request = request.timeout(STATUS_TIMEOUT);
        }
        for (key, value) in query {
            request = request.query(key, value);
        }
        request.call().map_err(failure)
    }

    fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, Failure> {
        // Read from the line: the text of a long list is never held whole.
        let reader = BufReader::new(self.call(path, query)?.into_reader());
        serde_json::from_reader(reader).map_err(|e| match e.classify() {
            serde_json::error::Category::Io | serde_json::error::Category::Eof => Failure::Other(format!("{path}: {e}")),
            _ => Failure::Stranger(format!("{path}: {e}")),
        })
    }

    fn list_albums(&self, query: &[(&str, &str)]) -> Result<Vec<Album>, Failure> {
        Ok(self.get::<Albums>("/albums", query)?.albums.into_iter().map(album).collect())
    }

    fn find_albums(&self, query: &[(&str, &str)]) -> Vec<Album> {
        or_empty("albums", self.list_albums(query))
    }

    fn list_artists(&self, query: &[(&str, &str)]) -> Result<Vec<(Artist, usize)>, Failure> {
        Ok(self.get::<Artists>("/artists", query)?.artists.into_iter().map(artist).collect())
    }

    fn find_artists(&self, query: &[(&str, &str)]) -> Vec<(Artist, usize)> {
        or_empty("artists", self.list_artists(query))
    }

    /// None if ampd does not answer.
    pub fn status(&self) -> Option<Status> {
        self.get("/library", &[]).map_err(|e| warn!("ampd: {}", LibraryError::from(e))).ok()
    }

    pub fn scan(&self) -> Result<Scan, LibraryError> {
        Ok(self.get("/library/scan", &[])?)
    }

    /// All albums, with the number of their tracks but not the tracks.
    pub fn albums(&self) -> Result<Vec<Album>, LibraryError> {
        Ok(self.list_albums(&[])?)
    }

    pub fn albums_of(&self, artist: &Identifier) -> Vec<Album> {
        self.find_albums(&[("artist", &artist.to_string())])
    }

    /// Each with the number of its albums, but without its biography.
    pub fn artists(&self) -> Result<Vec<(Artist, usize)>, LibraryError> {
        Ok(self.list_artists(&[])?)
    }

    fn one<T: DeserializeOwned>(&self, path: String) -> Option<T> {
        match self.get(&path, &[]) {
            Ok(entry) => Some(entry),
            Err(Failure::NotFound) => None,
            Err(e) => {
                warn!("ampd: {}: {}", path, LibraryError::from(e));
                None
            }
        }
    }

    /// With its tracks.
    pub fn album(&self, id: &Identifier) -> Option<Album> {
        // ampd's ids are numbers. Anything else would change the path.
        self.one(format!("/albums/{}", id.numeric()?)).map(album)
    }

    pub fn artist(&self, id: &Identifier) -> Option<(Artist, usize)> {
        self.one(format!("/artists/{}", id.numeric()?)).map(artist)
    }

    pub fn artist_named(&self, name: &str) -> Option<Artist> {
        let exact = self.find_artists(&[("name", name)]).into_iter().next();
        let (found, _) = exact.or_else(|| {
            let lower = name.to_lowercase();
            self.find_artists(&[("text", name)]).into_iter().find(|(a, _)| a.name.to_lowercase() == lower)
        })?;
        self.artist(&found.id).map(|(artist, _)| artist)
    }

    pub fn artist_with_mbid(&self, mbid: &str) -> Option<Artist> {
        let (found, _) = self.find_artists(&[("mbid", mbid)]).into_iter().next()?;
        self.artist(&found.id).map(|(artist, _)| artist)
    }

    /// With its tracks. The case of the artist does not matter.
    pub fn album_named(&self, artist: &str, name: &str) -> Option<Album> {
        let artist = self.artist_named(artist)?;
        let found = self.find_albums(&[("artist", &artist.id.to_string()), ("name", name)]);
        self.album(&found.first()?.id)
    }

    pub fn album_of_track(&self, path: &str) -> Option<Album> {
        let found = or_empty("tracks", self.get::<Tracks>("/tracks", &[("path", path)]).map(|t| t.tracks));
        self.album(&id(found.first()?.album_id.as_ref()?))
    }

    /// As tagged, sorted.
    pub fn list_genres(&self) -> Result<Vec<String>, LibraryError> {
        let mut genres: Vec<String> = self.get::<Genres>("/genres", &[])?.genres.into_iter().map(|g| g.name).collect();
        genres.sort_unstable();
        Ok(genres)
    }

    pub fn genres(&self) -> Vec<String> {
        self.list_genres().unwrap_or_else(|e| {
            warn!("ampd: cannot read genres: {}", e);
            Vec::new()
        })
    }

    /// Albums with any genre that is `genre` after the cleanup.
    pub fn albums_of_genre(&self, genre: &str) -> Vec<Album> {
        let wanted = genre.to_lowercase();
        let tagged: Vec<String> = self
            .genres()
            .into_iter()
            .filter(|g| clean_genres_global(vec![g.clone()]).iter().any(|c| c.to_lowercase() == wanted))
            .collect();
        // Without any filter the answer would be every album. Many are asked
        // for in parts, so that the address does not get too long.
        let mut seen = std::collections::HashSet::new();
        tagged
            .chunks(50)
            .flat_map(|part| self.find_albums(&part.iter().map(|g| ("genre", g.as_str())).collect::<Vec<_>>()))
            .filter(|a| seen.insert(a.id.clone()))
            .collect()
    }

    /// From the album's folder, or else from inside its files. None if ampd
    /// says that there is none.
    pub fn cover(&self, album: &Identifier) -> Result<Option<(Vec<u8>, String)>, LibraryError> {
        use std::io::Read;
        let Some(id) = album.numeric() else { return Ok(None) };
        let answer = match self.call(&format!("/albums/{id}/cover"), &[]) {
            Ok(answer) => answer,
            Err(Failure::NotFound) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let kind = answer.content_type().to_string();
        let mut data = Vec::new();
        let read = answer.into_reader().take(MAX_IMAGE).read_to_end(&mut data);
        read.map_err(|e| LibraryError::ConnectionError(format!("a cover broke off: {e}")))?;
        Ok(Some((data, kind)))
    }

    pub fn apply(&self, batch: &EnrichmentBatch) -> Result<Applied, EnrichmentError> {
        let request = self.agent.post(&format!("{}/enrichment", self.base)).set("Content-Type", "application/json");
        let text = serde_json::to_string(batch).expect("a batch is valid JSON");
        match request.send_string(&text) {
            Ok(answer) => serde_json::from_reader(answer.into_reader()).map_err(|e| {
                warn!("ampd: unexpected answer to an enrichment batch: {}", e);
                EnrichmentError::NoSuchLibrary
            }),
            Err(ureq::Error::Status(409, _)) => {
                Err(EnrichmentError::Stale { current_generation: self.status().map(|s| s.generation) })
            }
            Err(e) => {
                warn!("ampd: an enrichment batch was not stored: {}", LibraryError::from(failure(e)));
                Err(EnrichmentError::NoSuchLibrary)
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::io::{BufRead, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    const ALBUM: &str = r#""id":"12","name":"Abbey Road","artists":["The Beatles"],"album_artist":"The Beatles","date":"1969-09-26","genres":["Rock"],"folder":"b/ar","track_count":2,"duration_ms":1000"#;
    const ARTIST: &str = r#"{"id":"7","name":"The Beatles","is_multi":false,"album_count":3,"metadata":{"mbid":["m"],"genres":["Rock"],"thumb_url":["t"],"banner_url":[],"biography":"Four","biography_source":null}}"#;
    const TRACK: &str = r#"{"id":"1","path":"b/ar/01.flac","title":null,"artists":["Ringo"],"album":"Abbey Road","album_id":"12","album_artists":[],"track":1,"disc":null,"date":null,"genres":[],"duration_ms":5,"sample_rate":44100,"bits":16,"channels":2,"playable":true}"#;

    /// Answers as ampd does, and remembers what it was asked.
    pub(in crate::players::mpd) fn stand_in() -> (String, Arc<Mutex<Vec<String>>>) {
        stand_in_after(0)
    }

    /// The first `sick` answers are errors.
    pub(in crate::players::mpd) fn stand_in_after(sick: usize) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let target = first.split(' ').nth(1).unwrap().to_string();
                log.lock().push(target.clone());
                let scans = log.lock().iter().filter(|t| *t == "/library/scan").count();
                let (status, answer) = match target.as_str() {
                    _ if log.lock().len() <= sick => (500, String::new()),
                    "/library/scan" if scans > 2 => (200, r#"{"running":false,"files_found":0,"reading":[],"last":{"added":1}}"#.into()),
                    "/library/scan" => (200, r#"{"running":true,"started":1,"files_found":100,"counted":true,"to_read":90,"read":15,"unreadable":0,"percent":25.0,"remaining_s":7300,"folder":null,"reading":["x"],"song":{"path":"p","title":"SOS","artist":"ABBA","album":"Gold"},"last":null}"#.into()),
                    "/library" => (200, r#"{"albums":11,"artists":22,"tracks":33,"scanning":false,"version":"v5","generation":"g1"}"#.into()),
                    "/albums/12" => (200, format!(r#"{{{ALBUM},"tracks":[{TRACK}]}}"#)),
                    "/albums/12/cover" => (200, "\u{7f}picture".into()),
                    // One without a cover, one whose cover cannot be read.
                    "/albums/20" | "/albums/21" => (200, format!(r#"{{{},"tracks":[{TRACK}]}}"#, ALBUM.replace("Abbey Road", "Bare"))),
                    "/albums/21/cover" => (500, String::new()),
                    "/artists/7" => (200, ARTIST.into()),
                    "/genres" => (200, r#"{"genres":[{"name":"Rock","albums":1},{"name":"Jazz","albums":2}]}"#.into()),
                    "/enrichment" if body.contains("old") => (409, "{}".into()),
                    "/enrichment" => (200, r#"{"artists":1,"albums":0,"library_version":"v6"}"#.into()),
                    t if t.starts_with("/albums?name=none") => (200, r#"{"version":"v5","albums":[]}"#.into()),
                    t if t == "/albums" || t.starts_with("/albums?") => (200, format!(r#"{{"version":"v5","albums":[{{{ALBUM}}}]}}"#)),
                    "/artists?name=the+beatles" | "/artists?name=the%20beatles" => (200, r#"{"version":"v5","artists":[]}"#.into()),
                    t if t == "/artists" || t.starts_with("/artists?") => (200, format!(r#"{{"version":"v5","artists":[{ARTIST}]}}"#)),
                    t if t.starts_with("/tracks?path=b") => (200, format!(r#"{{"version":"v5","tracks":[{TRACK}]}}"#)),
                    t if t.starts_with("/tracks") => (200, r#"{"version":"v5","tracks":[]}"#.into()),
                    _ => (404, "{}".to_string()),
                };
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len());
            }
        });
        (address, asked)
    }

    pub(in crate::players::mpd) fn library() -> (AmpdLibrary, Status, Arc<Mutex<Vec<String>>>) {
        let (address, asked) = stand_in();
        let (library, status) = AmpdLibrary::find_at(&address).unwrap().unwrap();
        (library, status, asked)
    }

    #[test]
    fn only_a_server_on_this_device_that_answers_is_ampd() {
        assert!(AmpdLibrary::find("192.0.2.1", &library().0.base).unwrap().is_none());
        // Bound and dropped: nobody listens there.
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(AmpdLibrary::find_at(&format!("http://{free}")).unwrap().is_none());
        assert_eq!(library().1.tracks, 33);
    }

    /// Greets every client with `greeting`, whatever it asks.
    pub(in crate::players::mpd) fn stranger(greeting: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let _ = s.read(&mut [0; 1000]);
                let _ = s.write_all(greeting.as_bytes());
            }
        });
        address
    }

    /// The library of a real MPD must load whatever else runs on the device.
    #[test]
    fn another_program_on_the_port_is_not_ampd() {
        for greeting in [
            "OK MPD 0.24.0\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\n<html>",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
            "HTTP/1.1 401 No\r\nContent-Length: 0\r\n\r\n",
        ] {
            assert!(AmpdLibrary::find_at(&stranger(greeting)).unwrap().is_none(), "{greeting}");
        }
    }

    #[test]
    fn a_list_that_breaks_off_is_an_error_and_not_a_short_list() {
        let address = stranger("HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"version\":\"v\",\"albums\":[");
        let library = AmpdLibrary { base: address, agent: ureq::agent() };
        assert!(library.albums().is_err() && library.artists().is_err());
    }

    #[test]
    fn a_failure_of_its_own_is_an_error_and_not_a_no() {
        assert!(AmpdLibrary::find_at(&stranger("HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n")).is_err());
    }

    #[test]
    fn an_album_has_what_the_mpd_protocol_gave() {
        let (library, ..) = library();
        let album = library.album(&Identifier::Numeric(12)).unwrap();
        assert_eq!(album.name, "Abbey Road");
        assert_eq!(*album.artists.lock(), ["The Beatles"]);
        assert_eq!(album.artists_flat.as_deref(), Some("The Beatles"));
        assert_eq!(album.release_date, chrono::NaiveDate::from_ymd_opt(1969, 9, 26));
        assert_eq!(album.tracks_count, Some(2));
        let tracks = album.tracks.lock();
        assert_eq!(tracks[0].name, "01.flac", "the file name in place of a title");
        assert_eq!(tracks[0].artist.as_deref(), Some("Ringo"));
        assert_eq!(tracks[0].uri.as_deref(), Some("b/ar/01.flac"));
        assert_eq!((tracks[0].disc_number.as_deref(), tracks[0].track_number), (Some("1"), Some(1)));
        assert!(library.album(&Identifier::Numeric(13)).is_none());
        // Not a way to other addresses.
        assert!(library.album(&Identifier::String("12/cover".into())).is_none());
    }

    #[test]
    fn artists_are_found_in_any_case() {
        let (library, _, asked) = library();
        assert_eq!(library.artist_named("the beatles").unwrap().name, "The Beatles");
        assert_eq!(asked.lock().len(), 4, "{asked:?}");
        assert!(library.artist_named("beatles").is_some_and(|a| a.name == "The Beatles"), "the exact question is ampd's to answer");
        assert_eq!(library.artist(&Identifier::Numeric(7)).unwrap().1, 3);
        assert_eq!(library.artist_with_mbid("m").unwrap().metadata.as_ref().unwrap().biography.as_deref(), Some("Four"));
        assert_eq!(library.album_named("the beatles", "Abbey Road").unwrap().tracks.lock().len(), 1);
    }

    #[test]
    fn a_track_leads_to_its_album() {
        let (library, ..) = library();
        assert_eq!(library.album_of_track("b/ar/01.flac").unwrap().name, "Abbey Road");
        assert!(library.album_of_track("x.flac").is_none());
    }

    /// Without any filter ampd would send every album.
    #[test]
    fn an_unknown_genre_has_no_albums() {
        let (library, _, asked) = library();
        assert_eq!(library.genres(), ["Jazz", "Rock"]);
        assert!(library.albums_of_genre("polka").is_empty());
        assert!(!asked.lock().iter().any(|t| t.starts_with("/albums")));
        assert_eq!(library.albums_of_genre("rock").len(), 1);
        assert!(asked.lock().iter().any(|t| t == "/albums?genre=Rock"));
    }

    #[test]
    fn a_scan_is_described_in_a_line() {
        let (library, ..) = library();
        let scan = library.scan().unwrap();
        assert_eq!((scan.done(), scan.percent), (25, Some(25.0)));
        assert_eq!(scan.describe(), "Reading tags, 15 of 90 files, about 2.0 h left: ABBA - Gold - SOS");
        let counting = Scan { files_found: 7, folder: Some("nas/ABBA".into()), ..Scan::default() };
        assert_eq!(counting.describe(), "Looking for music, 7 files found: nas/ABBA");
    }

    #[test]
    fn covers_come_with_their_kind() {
        let (library, ..) = library();
        assert_eq!(library.cover(&Identifier::Numeric(12)).unwrap(), Some((b"\x7fpicture".to_vec(), "image/jpeg".into())));
        assert!(library.cover(&Identifier::Numeric(13)).unwrap().is_none());
    }

    #[test]
    fn enrichment_is_handed_on_and_an_old_batch_refused() {
        let (library, ..) = library();
        let batch = |generation: &str| EnrichmentBatch { library_generation: Some(generation.into()), ..Default::default() };
        assert_eq!(library.apply(&batch("g1")).unwrap(), Applied { artists: 1, albums: 0, library_version: Some("v6".into()) });
        assert_eq!(library.apply(&batch("old")), Err(EnrichmentError::Stale { current_generation: Some("g1".into()) }));
    }
}
