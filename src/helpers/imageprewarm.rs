use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Datelike;
use log::{debug, info, warn};
use parking_lot::Mutex;

use crate::data::{Album, Identifier};
use crate::helpers::imagecache::{prepare_variants, Prepared};
use crate::helpers::imageresize::prewarm_sizes;
use crate::helpers::{attributecache, backgroundjobs};

const JOB: &str = "imagecache_prewarm";

/// The pause after an album, as a multiple of the time its covers took.
///
/// The job exists to make the first scroll fast, not to win a race with
/// playback, so it spends the clear minority of its time working: a third of
/// one core, whatever the machine. A fixed pause is too short on a slow one
/// and wasted on a fast one. Albums with nothing to do are not followed by one.
const PAUSE_PER_WORK: u32 = 2;

/// So many covers in a row that cannot be read mean that the server, or the
/// drive with the music, is away. The next load of the library tries again.
const MAX_FAILURES: usize = 5;

/// Nothing is fetched with less free space than this. The variants of 12,000
/// albums take about half a gigabyte.
const MIN_FREE: u64 = 1 << 30;

/// Looking for a cover that does not exist takes a look into the folder and
/// the files of the album, so it is not repeated at every start. This only
/// concerns the preparation: a client that asks for the cover still gets one
/// that was added since.
const NO_COVER_FOR: u64 = 30 * 24 * 3600;

/// An image and its MIME type.
pub type Cover = (Vec<u8>, String);

/// Finds the cover of an album. `Ok(None)` if it certainly has none.
pub type Fetch = Box<dyn Fn(&Identifier) -> Result<Option<Cover>, String> + Send>;

struct Request {
    list: Box<dyn FnOnce() -> Vec<Album> + Send>,
    fetch: Option<Fetch>,
}

/// One walk at a time, however often the library is loaded: two would do the
/// same work twice over. A request made during a walk replaces it, because
/// the walk takes hours and its list of albums is out of date. What the old
/// walk made is found by the new one, so little is lost.
#[derive(Default)]
struct Queue {
    running: bool,
    next: Option<Request>,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { running: false, next: None });

impl Queue {
    /// True if the caller has to start the thread that serves the requests.
    fn add(&mut self, request: Request) -> bool {
        self.next = Some(request);
        !std::mem::replace(&mut self.running, true)
    }

    /// The next request. None ends the thread.
    fn take(&mut self) -> Option<Request> {
        let next = self.next.take();
        self.running = next.is_some();
        next
    }
}

/// A panic must not keep later requests from being served.
struct Release;

impl Drop for Release {
    fn drop(&mut self) {
        if std::thread::panicking() {
            QUEUE.lock().running = false;
        }
    }
}

/// Generate the album-grid variants for every album, in the background.
///
/// Every rung in the configured pre-warm sizes is generated for each album,
/// because a client picks its grid size from the display scale and any of
/// them may be the first thing asked for. Albums that have them all are
/// skipped, so a restart mid-walk is cheap and a rescan is nearly free.
///
/// Without `fetch`, only covers whose original is in the image cache are done.
pub fn prewarm_album_variants_in_background(
    list: impl FnOnce() -> Vec<Album> + Send + 'static,
    fetch: Option<Fetch>,
) {
    if prewarm_sizes().is_empty() {
        info!("Thumbnail pre-warm disabled: no pre-warm sizes configured");
        return;
    }
    if !QUEUE.lock().add(Request { list: Box::new(list), fetch }) {
        debug!("Thumbnail pre-warm already running; it starts again with the new list");
        return;
    }
    std::thread::spawn(|| {
        let _release = Release;
        stay_out_of_the_way();
        loop {
            // Not in a `while let`, which would hold the lock during the walk.
            let Some(request) = QUEUE.lock().take() else { break };
            serve(request);
        }
    });
}

/// Run only when nothing else wants the processor.
fn stay_out_of_the_way() {
    // On Linux, 0 is the calling thread and not the whole process.
    #[cfg(target_os = "linux")]
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) } != 0 {
        debug!("Cannot lower the priority of the thumbnail pre-warm");
    }
}

fn serve(request: Request) {
    if let Err(e) = backgroundjobs::register_job(JOB.to_string(), "Cover Art Thumbnail Generation".to_string()) {
        debug!("Not starting thumbnail pre-warm: {}", e);
        return;
    }
    // Snapshot what we need so the library lock is not held while decoding.
    let albums: Vec<(Identifier, String, String)> = (request.list)()
        .into_iter()
        .map(|a| {
            let artist = a.artists.lock().first().cloned().unwrap_or_else(|| "Unknown Artist".to_string());
            let year = a.release_date.map(|d| d.year());
            let key = crate::helpers::local_coverart::album_cache_key(&artist, &a.name, year);
            (a.id, a.name, format!("{key}/cover"))
        })
        .collect();
    info!("Pre-warming {:?}px cover art thumbnails for {} albums", prewarm_sizes(), albums.len());

    let started = Instant::now();
    let done = walk(&albums, prewarm_sizes(), request.fetch, std::thread::sleep, || QUEUE.lock().next.is_some());
    info!("Thumbnail pre-warm ended after {:.0?}: {:?}", started.elapsed(), done);
    if let Err(e) = backgroundjobs::complete_job(JOB) {
        warn!("Failed to complete thumbnail pre-warm job: {}", e);
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Done {
    made: usize,
    already: usize,
    without_cover: usize,
    failed: usize,
}

fn walk(
    albums: &[(Identifier, String, String)],
    sizes: &[u32],
    mut fetch: Option<Fetch>,
    pause: impl Fn(Duration),
    outdated: impl Fn() -> bool,
) -> Done {
    let mut done = Done::default();
    let mut failures_in_a_row = 0;
    for (index, (id, name, base)) in albums.iter().enumerate() {
        if outdated() {
            break;
        }
        if index % 50 == 0 {
            let _ = backgroundjobs::update_job(
                JOB,
                Some(format!("Generating thumbnails: {}", name)),
                Some(index),
                Some(albums.len()),
            );
            if fetch.is_some() && !enough_space() {
                warn!("Little free space: only covers already in the image cache get thumbnails");
                fetch = None;
            }
        }

        let started = Instant::now();
        let none_key = format!("imageprewarm:none:{base}");
        let mut asked = false;
        let result = prepare_variants(base, sizes, || {
            let Some(fetch) = &fetch else { return Ok(None) };
            if let Ok(Some(true)) = attributecache::get::<bool>(&none_key) {
                return Ok(None);
            }
            asked = true;
            fetch(id)
        });
        match result {
            Ok(Prepared::Already) => {
                done.already += 1;
                continue;
            }
            Ok(Prepared::Made) => done.made += 1,
            Ok(Prepared::NoOriginal | Prepared::Unusable) => {
                done.without_cover += 1;
                if !asked {
                    continue;
                }
                if let Err(e) = attributecache::set_with_ttl(&none_key, &true, NO_COVER_FOR) {
                    debug!("Cannot remember that {} has no cover: {}", base, e);
                }
            }
            Err(e) => {
                debug!("No thumbnails for {}: {}", base, e);
                done.failed += 1;
                failures_in_a_row += 1;
                if failures_in_a_row == MAX_FAILURES {
                    warn!("Thumbnail pre-warm gives up, covers cannot be read or stored: {}", e);
                    break;
                }
                pause(started.elapsed() * PAUSE_PER_WORK);
                continue;
            }
        }
        failures_in_a_row = 0;
        pause(started.elapsed() * PAUSE_PER_WORK);
    }
    done
}

fn enough_space() -> bool {
    let dir = crate::helpers::imagecache::get_image_cache().base_path().clone();
    free_space(&dir).is_some_and(|free| free >= MIN_FREE)
}

/// What a normal user can still write there, in bytes.
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut found = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path ends with a NUL, and `found` is only read if it was filled.
    let found = unsafe {
        if libc::statvfs(path.as_ptr(), found.as_mut_ptr()) != 0 {
            return None;
        }
        found.assume_init()
    };
    // The types differ between 32 and 64 bit systems.
    #[allow(clippy::unnecessary_cast)]
    Some(found.f_bavail as u64 * found.f_frsize as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::Arc;

    fn request() -> Request {
        Request { list: Box::new(Vec::new), fetch: None }
    }

    #[test]
    fn one_thread_serves_the_latest_request() {
        let mut queue = Queue::default();
        assert!(queue.add(request()), "nobody serves yet");
        assert!(!queue.add(request()), "the thread is being started");
        assert!(queue.take().is_some());
        assert!(!queue.add(request()), "during a walk");
        assert!(queue.take().is_some());
        assert!(queue.take().is_none(), "the thread ends");
        assert!(queue.add(request()), "a new one is needed");
    }

    #[test]
    fn free_space_is_known_only_where_there_is_a_folder() {
        assert!(free_space(Path::new("/")).is_some());
        assert!(free_space(Path::new("/no/such/folder")).is_none());
    }

    fn picture() -> Cover {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(300, 300)).write_to(&mut buf, image::ImageFormat::Png).unwrap();
        (buf.into_inner(), "image/png".into())
    }

    /// Albums 1 to `count`. Even ones have a cover, odd ones have none or a
    /// damaged one, and all from `away` on cannot be read.
    struct Shelf {
        albums: Vec<(Identifier, String, String)>,
        asked: Arc<Mutex<Vec<Identifier>>>,
        away: u64,
        _dir: tempfile::TempDir,
    }

    impl Shelf {
        fn new(count: u64, away: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            crate::helpers::imagecache::ImageCache::initialize(dir.path().join("images")).unwrap();
            attributecache::AttributeCache::initialize_global(dir.path().join("attributes")).unwrap();
            let album = |n| (Identifier::Numeric(n), format!("Album {n}"), format!("albums/a/{n}/cover"));
            Self { albums: (1..=count).map(album).collect(), asked: Default::default(), away, _dir: dir }
        }

        fn fetch(&self) -> Option<Fetch> {
            let (asked, away) = (self.asked.clone(), self.away);
            Some(Box::new(move |id| {
                asked.lock().push(id.clone());
                match id {
                    Identifier::Numeric(n) if *n >= away => Err("away".into()),
                    Identifier::Numeric(n) if n % 2 == 0 => Ok(Some(picture())),
                    Identifier::Numeric(n) if n % 4 == 1 => Ok(Some((b"damaged".to_vec(), "image/png".into()))),
                    _ => Ok(None),
                }
            }))
        }

        /// What was done, how often it paused and how often it asked.
        fn walk(&self, fetch: Option<Fetch>) -> (Done, usize, usize) {
            self.asked.lock().clear();
            let pauses = Cell::new(0);
            let done = walk(&self.albums, &[140, 200], fetch, |_| pauses.set(pauses.get() + 1), || false);
            (done, pauses.get(), self.asked.lock().len())
        }
    }

    #[test]
    #[serial_test::serial]
    fn covers_are_fetched_once_and_done_albums_cost_no_pause() {
        let shelf = Shelf::new(4, 99);
        let nothing = Done { without_cover: 4, ..Default::default() };
        assert_eq!(shelf.walk(None), (nothing, 0, 0), "nothing is in the image cache");
        let first = Done { made: 2, without_cover: 2, ..Default::default() };
        assert_eq!(shelf.walk(shelf.fetch()), (first, 4, 4));
        let again = Done { already: 2, without_cover: 2, ..Default::default() };
        assert_eq!(shelf.walk(shelf.fetch()), (again, 0, 0));
    }

    #[test]
    #[serial_test::serial]
    fn a_library_that_is_away_ends_the_walk_and_is_not_remembered() {
        let shelf = Shelf::new(20, 3);
        let (done, _, asked) = shelf.walk(shelf.fetch());
        assert_eq!((done, asked), (Done { made: 1, without_cover: 1, failed: 5, ..Default::default() }, 7));
        let back = Shelf { away: 99, ..shelf };
        let (done, _, asked) = back.walk(back.fetch());
        assert_eq!((done, asked), (Done { made: 9, already: 1, without_cover: 10, failed: 0 }, 18));
    }

    #[test]
    #[serial_test::serial]
    fn a_new_request_ends_the_walk() {
        let shelf = Shelf::new(4, 99);
        let done = walk(&shelf.albums, &[140], shelf.fetch(), |_| {}, || shelf.asked.lock().len() == 2);
        assert_eq!(done, Done { made: 1, without_cover: 1, ..Default::default() });
    }
}
