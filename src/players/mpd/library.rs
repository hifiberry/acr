use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use parking_lot::{Mutex, RwLock};
use std::time::{Duration, Instant};
use log::{debug, info, warn, error};
use chrono::Datelike;
use crate::data::{Album, Artist, AlbumArtists, LibraryInterface, LibraryError};
use crate::data::library::{apply_batch, best_artist_match, check_generation, ArtistMatch, LibraryVersion, NewArtist};
use acr_types::enrichment::{
    Applied, EnrichmentBatch, EnrichmentError, EnrichmentSink,
};
use crate::players::mpd::ampd::{self, AmpdLibrary};
use crate::players::mpd::mpd::{MPDPlayerController, mpd_image_url};
use crate::helpers::url_encoding;
use crate::helpers::lyrics::LyricsProvider;
use crate::helpers::backgroundjobs::BackgroundJobs;

/// How often to ask something that may be ampd what it is.
const UNSURE_TRIES: u32 = 6;

/// The background job that shows ampd's scan.
const SCAN_JOB: &str = "ampd_library_scan";
/// ampd itself reports as often.
#[cfg(not(test))]
const SCAN_PACE: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const SCAN_PACE: std::time::Duration = std::time::Duration::from_millis(5);

/// MPD library interface that provides access to albums and artists
#[derive(Clone)]
pub struct MPDLibrary {
    /// MPD server hostname
    hostname: String,
    
    /// MPD server port
    port: u16,
    
    /// Cache of albums, key is album name
    albums: Arc<RwLock<HashMap<String, Album>>>,
    
    /// Cache of artists, key is artist name
    artists: Arc<RwLock<HashMap<String, Artist>>>,
    
    /// Album to artist relationships
    album_artists: Arc<RwLock<AlbumArtists>>,
    
    /// Flag indicating if library is loaded
    library_loaded: Arc<Mutex<bool>>,

    /// Increases whenever the library's contents change; drives the list ETags
    library_version: LibraryVersion,

    /// Library loading progress (0.0 - 1.0)
    loading_progress: Arc<Mutex<f32>>,
    
    /// Custom artist separators for splitting artist names
    artist_separators: Arc<Mutex<Option<Vec<String>>>>,
    
    /// Flag to control metadata enhancement
    enhance_metadata: bool,
    
    /// Set when the server is ampd, which is then asked instead of the maps
    /// above; they stay empty.
    ampd: Arc<RwLock<Option<AmpdLibrary>>>,

    ampd_address: String,

    /// Whether a thread reports what ampd's scan does.
    following: Arc<AtomicBool>,

    /// How long to wait before asking again whether the server is ampd.
    unsure_pause: Duration,

    /// Held while the library is read again: two loads at once would mix.
    refreshing: Arc<Mutex<()>>,

    /// Reference to the MPDPlayerController that owns this library
    controller: Arc<MPDPlayerController>,
}

impl MPDLibrary {
    /// Create a new MPD library interface with specific connection details
    pub fn with_connection(hostname: &str, port: u16, controller: Arc<MPDPlayerController>) -> Self {
        debug!("Creating new MPDLibrary with connection {}:{}", hostname, port);
        
        // Get the enhance_metadata setting from the controller, if available
        let enhance_metadata = controller.get_enhance_metadata().unwrap_or(true);
        
        MPDLibrary {
            hostname: hostname.to_string(),
            port,
            albums: Arc::new(RwLock::new(HashMap::new())),
            artists: Arc::new(RwLock::new(HashMap::new())),
            album_artists: Arc::new(RwLock::new(AlbumArtists::new())),
            library_loaded: Arc::new(Mutex::new(false)),
            library_version: LibraryVersion::new(),
            loading_progress: Arc::new(Mutex::new(0.0)),
            artist_separators: Arc::new(Mutex::new(None)),
            enhance_metadata,
            ampd: Arc::new(RwLock::new(None)),
            ampd_address: ampd::ADDRESS.to_string(),
            following: Arc::new(AtomicBool::new(false)),
            unsure_pause: Duration::from_secs(5),
            refreshing: Arc::new(Mutex::new(())),
            controller,
        }
    }

    fn ampd(&self) -> Option<AmpdLibrary> {
        self.ampd.read().clone()
    }

    /// Ask ampd from now on, and drop what was loaded.
    fn use_ampd(&self, ampd: AmpdLibrary, status: ampd::Status) {
        info!("The library is read from ampd as needed: {} albums, {} tracks", status.albums, status.tracks);
        *self.ampd.write() = Some(ampd.clone());
        *self.albums.write() = HashMap::new();
        *self.artists.write() = HashMap::new();
        *self.album_artists.write() = AlbumArtists::new();
        *self.loading_progress.lock() = 1.0;
        *self.library_loaded.lock() = true;
        self.controller.notify_library_changed(Some(status.version), Some(status.generation));
        self.follow_scan();
        if self.enhance_metadata {
            let covers = ampd.clone();
            crate::helpers::imageprewarm::prewarm_album_variants_in_background(
                move || ampd.albums().unwrap_or_default(),
                Some(Box::new(move |id| covers.cover(id).map_err(|e| e.to_string()))),
            );
        }
    }

    /// ampd's library, if the server is ampd. Something that is there but gives
    /// no answer is asked again for a while: after a boot, ampd waits for a
    /// busy disk. Loading over the MPD protocol instead would work, but keep a
    /// copy of the whole library in memory until the next refresh.
    fn find_ampd(&self) -> Result<Option<(AmpdLibrary, ampd::Status)>, LibraryError> {
        let mut tries = 1;
        loop {
            match AmpdLibrary::find(&self.hostname, &self.ampd_address) {
                Err(e) if tries < UNSURE_TRIES && self.ampd().is_none() => {
                    info!("Not known yet whether this is ampd ({}); asking again", e);
                    tries += 1;
                    std::thread::sleep(self.unsure_pause);
                }
                result => return result,
            }
        }
    }

    /// Report what ampd's scan does until it ends, if one is running. False if
    /// the server is not ampd.
    pub fn follow_scan(&self) -> bool {
        let Some(ampd) = self.ampd() else { return false };
        if self.following.swap(true, Ordering::SeqCst) {
            return true;
        }
        let (following, controller) = (self.following.clone(), self.controller.clone());
        std::thread::spawn(move || {
            let jobs = BackgroundJobs::instance();
            let (mut told, mut failures) = (false, 0);
            loop {
                match ampd.scan() {
                    Ok(scan) if scan.running => {
                        failures = 0;
                        if !std::mem::replace(&mut told, true) {
                            let _ = jobs.register_job(SCAN_JOB.to_string(), "Music library scan".to_string());
                        }
                        // Without a total there is no percentage to show.
                        let (done, total) = match scan.percent {
                            Some(_) if scan.counted => (Some(scan.done()), Some(scan.files_found)),
                            _ => (None, None),
                        };
                        let _ = jobs.update_job(SCAN_JOB, Some(scan.describe()), done, total);
                        let song = scan.song.unwrap_or_default();
                        let title = song.title.or((!song.path.is_empty()).then_some(song.path));
                        controller.notify_database_update(song.artist, song.album, title, scan.percent);
                    }
                    // It may be starting again.
                    Err(e) if told && failures < 5 => {
                        debug!("Cannot read the progress of the scan: {}", e);
                        failures += 1;
                    }
                    _ => break,
                }
                std::thread::sleep(SCAN_PACE);
            }
            if told {
                let _ = jobs.complete_job(SCAN_JOB);
                controller.notify_database_update(None, None, None, Some(100.0));
            }
            following.store(false, Ordering::SeqCst);
        });
        true
    }

    /// The connection to the server is a new one, and so may be the server: ask
    /// again where the library is. With MPD before and after, nothing is done.
    pub fn server_is_back(&self) {
        if !self.is_loaded() {
            return;
        }
        let is_ampd = matches!(AmpdLibrary::find(&self.hostname, &self.ampd_address), Ok(Some(_)));
        if is_ampd || self.ampd().is_some() {
            if let Err(e) = self.refresh_library() {
                warn!("Cannot read the library after a reconnect: {}", e);
            }
        }
    }

    fn with_album_fields(&self, mut albums: Vec<Album>) -> Vec<Album> {
        albums.iter_mut().for_each(|album| self.populate_calculated_album_fields(album));
        albums
    }

    fn with_artist_fields(&self, mut artist: Artist) -> Artist {
        self.populate_calculated_artist_fields(&mut artist);
        artist
    }
    
    /// Populate calculated fields in album objects
    /// 
    /// This adds derived fields like cover_art URL for albums that don't have them yet
    /// these calculates fields are not stored, but only calculated on demand
    pub fn populate_calculated_album_fields(&self, album: &mut Album) {
        // Add cover_art URL if not present
        if album.cover_art.is_none() {
            if let crate::data::Identifier::Numeric(album_id) = album.id {
                // Use the mpd_image_url function from MPD controller
                let image_url = format!("{}/album:{}",
                    mpd_image_url(), album_id);
                album.cover_art = Some(image_url);
            }
        }
    }

    /// Populate calculated fields in artist objects
    /// 
    /// This adds derived fields like image URLs for artists that don't have them yet
    /// These calculated fields are not stored, but only calculated on demand
    pub fn populate_calculated_artist_fields(&self, artist: &mut Artist) {
        // Initialize metadata if not present
        if artist.metadata.is_none() {
            artist.metadata = Some(crate::data::ArtistMeta::new());
        }
        
        // Add artist image URL if not present in thumb_url
        if let Some(ref mut metadata) = artist.metadata {
            if metadata.thumb_url.is_empty() {
                // Use the coverart API endpoint for artist images
                let encoded_name = crate::helpers::url_encoding::encode_url_safe(&artist.name);
                let api_url = format!("{}/coverart/artist/{}/image", crate::constants::API_PREFIX, encoded_name);
                metadata.thumb_url = vec![api_url];
            }
        }
        
        // Note: Metadata updates (biography, MBIDs, genres) are only done during library loading
        // to avoid expensive operations on every API access. All metadata should be populated
        // during the initial library load and background update processes.
    }

    /// Get the current library loading progress (0.0 to 1.0)
    pub fn get_loading_progress(&self) -> f32 {
        let progress = self.loading_progress.lock();
        *progress
    }

    /// A handle on this library's version counter, for the background updaters.
    pub fn version(&self) -> LibraryVersion {
        self.library_version.clone()
    }

    /// Empty the album map and mark the library reloaded — one step,
    /// deliberately.
    ///
    /// These are one operation because performing either without the other is a
    /// silent bug, and both directions are silent:
    ///
    /// - Clearing without bumping merges a batch of enrichment results computed
    ///   against the *previous* library into the new one. That is the exact
    ///   write the 409 exists to prevent, and nothing observable says it
    ///   happened: the results simply land on whichever albums now happen to
    ///   carry the ids the batch names.
    /// - Bumping without clearing refuses a batch computed against a perfectly
    ///   current library. Enrichment then stops for good, because a sweep does
    ///   not restart on a refusal — it waits for the next reload, which is not
    ///   coming.
    ///
    /// So clearing this map by any other route would break what the 409 means.
    /// A caller that needs to empty it calls this. The map is private to this
    /// module, which is what keeps that true from outside; inside it nothing stops
    /// a later edit clearing the map directly, so this is a strong convention and
    /// not an enforced one. It is still worth being a method rather than two
    /// adjacent lines:
    /// adjacency is a convention a later edit can undo without any test
    /// noticing, and a comment cannot stop it.
    ///
    /// The generation therefore names a reload of the *album* map specifically.
    /// The artists map is only ever added to — `create_artists` inserts names it
    /// does not already hold and removes none — so there is nothing there to
    /// invalidate a batch against. That makes the refusal conservative in the
    /// safe direction: it fires for every rebuild of the albums, which is the
    /// only rebuild that can strand a batch, and never claims to mean more.
    ///
    /// The bump is taken before the clear, which matters only for a caller that
    /// has already read the generation and passed the check: it narrows, rather
    /// than widens, the window in which such a batch can still reach the
    /// rebuilt map. The caller holds the map's write lock across this, so no
    /// merge can interleave with the two statements themselves.
    ///
    /// One other path ends a library's life without coming through here: on a
    /// connection retry `mpd.rs` puts a freshly constructed `MPDLibrary` into the
    /// controller rather than reloading this one. That is safe for a different
    /// reason — a new `LibraryVersion` carries a new nonce, so a generation held
    /// across the swap cannot match one issued after it — and it is worth
    /// knowing, because turning that replacement into a reuse of the existing
    /// counter would reintroduce exactly the stale merge this method prevents.
    fn reset_albums_for_reload(&self, albums: &mut HashMap<String, Album>) {
        self.library_version.bump_generation();
        albums.clear();

        // Announce the reload over the event stream, in the same operation
        // as the bump and the clear: a client holding a view of this library
        // should invalidate it now, not when the rebuild finishes minutes
        // later. The tokens travel raw — see `notify_library_changed`.
        //
        // This announcement says a rebuild has *started*, and `library_loaded`
        // is false for the whole of it. It is therefore not the one a consumer
        // that wants to read the library can act on; `mark_loaded_and_announce`
        // makes that one.
        self.controller.notify_library_changed(
            Some(self.library_version.token()),
            Some(self.library_version.generation_token()),
        );
    }

    /// Put freshly loaded albums into the album map.
    ///
    /// Keyed by id, not by name: two artists can each have a "Greatest Hits",
    /// and a name key keeps only the last one loaded.
    fn insert_loaded_albums(&self, map: &mut HashMap<String, Album>, albums: Vec<Album>) {
        for mut album in albums {
            self.populate_calculated_album_fields(&mut album);
            map.insert(crate::data::library::album_map_key(&album), album);
        }
    }

    /// Mark the library loaded and announce the finished load — one step, for
    /// the same reason as the reset above.
    ///
    /// **This is the announcement a consumer of `library_changed` acts on**, and
    /// pairing it with the flag is what keeps it that way. The reset's
    /// announcement is made while `library_loaded` is false and stays false
    /// until the rebuild ends, so anything that reacted to that event alone
    /// would ask `GET /api/library/mpd`, correctly decline to enrich a library
    /// that reports `is_loaded: false`, and then never hear that it had become
    /// readable. That is not a hypothetical: it is what the metadata daemon's
    /// library puller does, and with only the first announcement it would wait
    /// for its slow backstop sweep on every single load.
    ///
    /// A later edit that sets the flag somewhere else, or announces somewhere
    /// else, reopens that gap silently — which is why the two are one call.
    ///
    /// It runs after `refresh_library`'s closing bump so the tokens it names are
    /// the ones the library ends the load on, rather than a version two bumps
    /// stale.
    fn mark_loaded_and_announce(&self) {
        *self.library_loaded.lock() = true;
        self.controller.notify_library_changed(
            Some(self.library_version.token()),
            Some(self.library_version.generation_token()),
        );
    }

    // `request_enrichment` stood here, and it is gone rather than emptied.
    //
    // It built two lists -- every artist, every album without genres, plus the
    // album-artist strings the loader split -- and handed them to an injected
    // enricher. That enricher was `MetadataClient`, whose `enrich` sent a nudge
    // to the metadata daemon; when the nudge route went the call became a
    // no-op, and the lists were cloned and dropped once per load, tens of
    // thousands of allocations on a large library for nothing.
    //
    // Nothing is lost by deleting it. The metadata side builds the same two
    // lists for itself, from `GET /api/library/mpd/artists` and `/albums`, and
    // the split questions from each album's `album_artist` -- see
    // `audiocontrol_metadata::library_puller::pull`. What tells it to look is
    // the `library_changed` event `mark_loaded_and_announce` emits, which is a
    // route the metadata side subscribes to rather than one this daemon calls.

    /// Set custom artist separators for use in library operations
    pub fn set_artist_separators(&mut self, separators: Vec<String>) {
        debug!("Setting custom artist separators in MPDLibrary: {:?}", separators);
        {
            let mut sep_guard = self.artist_separators.lock();
            *sep_guard = Some(separators);
        }
    }
    
    /// Get custom artist separators for artist name splitting
    pub fn get_artist_separators(&self) -> Option<Vec<String>> {
        // Return the stored separators if available
        let sep_guard = self.artist_separators.lock();
        sep_guard.clone()
    }
    
    /// Check if cover art extraction from music files is enabled
    fn is_extract_coverart_enabled(&self) -> bool {
        self.controller.get_extract_coverart().unwrap_or(true)
    }
    
    /// Create a URL-safe base64 encoded image URL for a file path
    /// This shortens very long URL-encoded file paths to a URL-safe base64 encoded string
    pub fn create_encoded_image_url(&self, file_path: &str) -> String {
        let encoded_path = url_encoding::encode_url_safe(file_path);
        debug!("Created URL-safe base64 encoded path '{}' for: {}", encoded_path, file_path);
        format!("{}/{}", mpd_image_url(), encoded_path)
    }
    
    /// Retrieve album cover art for a specific URI using MPD's albumart command
    /// 
    /// Returns a tuple of (binary data, mime-type) of the cover art if found, None otherwise
    pub fn cover_art(&self, uri: &str) -> Option<(Vec<u8>, String)> {
        use std::io::{Read, BufRead, BufReader, Write};
        use std::net::TcpStream;
        debug!("Retrieving cover art for URI: {}", uri);

        // The URI goes into a quoted protocol argument, and part of it can
        // come from an HTTP request (`get_image` decodes an identifier).
        let quoted_uri = match mpd_quote_argument(uri) {
            Some(q) => q,
            None => {
                warn!("Refusing cover art request for a URI containing a line break");
                return None;
            }
        };
        
        // Connect to MPD server
        let stream = match TcpStream::connect(format!("{}:{}", self.hostname, self.port)) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to connect to MPD server: {}", e);
                return None;
            }
        };
        
        // A stalled MPD must not hold the caller (an HTTP worker) forever.
        let io_timeout = Some(std::time::Duration::from_secs(10));
        let _ = stream.set_read_timeout(io_timeout);
        let _ = stream.set_write_timeout(io_timeout);

        let mut reader = match stream.try_clone() {
            Ok(clone) => BufReader::new(clone),
            Err(e) => {
                error!("Failed to clone MPD connection: {}", e);
                return None;
            }
        };
        let mut writer = stream;
        
        // Read the welcome message
        let mut welcome = String::new();
        if reader.read_line(&mut welcome).is_err() {
            error!("Failed to read welcome message from MPD");
            return None;
        }
        
        if !welcome.starts_with("OK") {
            error!("Unexpected welcome message from MPD: {}", welcome);
            return None;
        }
        
        // Send albumart command with URI and offset 0
        let cmd = format!("albumart {} 0\n", quoted_uri);
        if writer.write_all(cmd.as_bytes()).is_err() {
            error!("Failed to send albumart command to MPD");
            return None;
        }
        
        // Read the size response
        let mut size_line = String::new();
        if reader.read_line(&mut size_line).is_err() {
            error!("Failed to read size response from MPD");
            return None;
        }
        
        // Check if we got an ACK error response instead of a size line
        if size_line.starts_with("ACK") {
            // This is an error from MPD (likely "No file exists" or similar)
            debug!("MPD returned error response: {}", size_line.trim());
            return None;
        }
        
        // Parse the size
        let size: usize = match size_line.strip_prefix("size: ") {
            Some(size_str) => match size_str.trim().parse() {
                Ok(size) => size,
                Err(e) => {
                    error!("Failed to parse cover art size: {}", e);
                    return None;
                }
            },
            None => {
                error!("Unexpected size response format: {}", size_line);
                return None;
            }
        };
        
        // Read the binary size line
        let mut binary_line = String::new();
        if reader.read_line(&mut binary_line).is_err() {
            error!("Failed to read binary size response from MPD");
            return None;
        }
        
        // Parse the binary chunk size
        let chunk_size: usize = match binary_line.strip_prefix("binary: ") {
            Some(size_str) => match size_str.trim().parse() {
                Ok(size) => size,
                Err(e) => {
                    error!("Failed to parse binary chunk size: {}", e);
                    return None;
                }
            },
            None => {
                error!("Unexpected binary size response format: {}", binary_line);
                return None;
            }
        };
        
        // Read the binary data
        let mut buffer = vec![0u8; chunk_size];
        match reader.read_exact(&mut buffer) {
            Ok(_) => {},
            Err(e) => {
                error!("Failed to read binary data from MPD: {}", e);
                return None;
            }
        }

        // Read the OK line (there might be an empty line before it)
        let mut ok_line = String::new();
        if reader.read_line(&mut ok_line).is_err() {
            error!("Failed to read OK line from MPD");
            return None;
        }
        
        // Handle empty line by reading another line if needed
        if ok_line.trim().is_empty() {
            ok_line.clear();
            if reader.read_line(&mut ok_line).is_err() {
                error!("Failed to read OK line after empty line from MPD");
                return None;
            }
        }
        
        if !ok_line.trim().eq("OK") {
            error!("Unexpected response after binary data: {}", ok_line);
            return None;
        }
        
        // If this is the complete image, we're done
        let mut full_data = buffer;
        
        // For larger images, we need to fetch multiple chunks
        if chunk_size < size {
            let mut offset = chunk_size;
            
            while offset < size {
                // Send command to get next chunk
                let cmd = format!("albumart {} {}\n", quoted_uri, offset);
                if writer.write_all(cmd.as_bytes()).is_err() {
                    error!("Failed to send albumart command for chunk at offset {}", offset);
                    return None;
                }
                
                // Read size line (we already know the full size)
                let mut size_line = String::new();
                if reader.read_line(&mut size_line).is_err() {
                    error!("Failed to read size response for chunk at offset {}", offset);
                    return None;
                }
                
                // Check for ACK errors in subsequent chunks
                if size_line.starts_with("ACK") {
                    error!("MPD returned error during chunk request at offset {}: {}", offset, size_line.trim());
                    return None;
                }
                
                // Read binary size line
                let mut binary_line = String::new();
                if reader.read_line(&mut binary_line).is_err() {
                    error!("Failed to read binary size for chunk at offset {}", offset);
                    return None;
                }
                
                // Parse the binary chunk size
                let chunk_size: usize = match binary_line.strip_prefix("binary: ") {
                    Some(size_str) => match size_str.trim().parse() {
                        Ok(size) => size,
                        Err(e) => {
                            error!("Failed to parse binary chunk size at offset {}: {}", offset, e);
                            return None;
                        }
                    },
                    None => {
                        error!("Unexpected binary size format at offset {}: {}", offset, binary_line);
                        return None;
                    }
                };
                
                // An empty chunk before the announced size is reached would
                // never advance the offset: give up instead of asking forever.
                if chunk_size == 0 {
                    error!("MPD returned an empty cover art chunk at offset {} of {}", offset, size);
                    return None;
                }

                // Read the binary data for this chunk
                let mut buffer = vec![0u8; chunk_size];
                match reader.read_exact(&mut buffer) {
                    Ok(_) => {},
                    Err(e) => {
                        error!("Failed to read binary data at offset {}: {}", offset, e);
                        return None;
                    }
                }
                
                // Append to our full data
                full_data.extend_from_slice(&buffer);
                
                // Read the OK line (there might be an empty line before it)
                let mut ok_line = String::new();
                if reader.read_line(&mut ok_line).is_err() {
                    error!("Failed to read OK line at offset {}", offset);
                    return None;
                }
                
                // Handle empty line by reading another line if needed
                if ok_line.trim().is_empty() {
                    ok_line.clear();
                    if reader.read_line(&mut ok_line).is_err() {
                        error!("Failed to read OK line after empty line at offset {}", offset);
                        return None;
                    }
                }
                
                if !ok_line.trim().eq("OK") {
                    error!("Unexpected response after binary data at offset {}: {}", offset, ok_line);
                    return None;
                }
                
                // Update offset for next chunk
                offset += chunk_size;
            }
        }
        
        // Detect MIME type based on image data
        let mime_type = Self::detect_mime_type(&full_data);
        
        debug!("Successfully retrieved cover art of size {} bytes with MIME type {}", full_data.len(), mime_type);
        Some((full_data, mime_type))
    }

    /// Detect the MIME type of an image from its binary data
    fn detect_mime_type(data: &[u8]) -> String {
        // Check for magic numbers in header bytes to identify image format
        if data.len() < 4 {
            return "application/octet-stream".to_string();
        }
        
        // JPEG starts with FF D8 FF
        if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
            return "image/jpeg".to_string();
        }
        
        // PNG starts with 89 50 4E 47 0D 0A 1A 0A
        if data.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
            return "image/png".to_string();
        }
        
        // GIF starts with "GIF87a" or "GIF89a"
        if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
            return "image/gif".to_string();
        }
        
        // WebP starts with "RIFF" followed by 4 bytes, followed by "WEBP"
        if data.len() >= 12 && 
           data.starts_with(b"RIFF") && 
           data[8..12].starts_with(b"WEBP") {
            return "image/webp".to_string();
        }
        
        // BMP starts with "BM"
        if data.starts_with(b"BM") {
            return "image/bmp".to_string();
        }
        
        // Default to binary if we can't identify it
        "application/octet-stream".to_string()
    }

    /// Get cover art for a specific track URL
    /// 
    /// This function fetches the cover art for a given track URL and optionally caches it.
    /// 
    /// # Arguments
    /// * `track_url` - The URL/path of the track to get cover art for
    /// * `cache_path` - Optional path to store the image in the cache
    /// 
    /// # Returns
    /// A tuple of (binary data, mime-type) of the cover art if found, None otherwise
    pub fn get_track_cover(&self, track_url: &str, cache_path: Option<&str>) -> Option<(Vec<u8>, String)> {
        // Check if we should look in the cache first
        if let Some(path) = cache_path {
            // Check if the track has a cover in the cache
            if let Ok((image_data, mime_type)) = crate::helpers::imagecache::get_image_with_mime_type(path) {
                debug!("Found cached cover art for track at {}", path);
                return Some((image_data, mime_type));
            }
        }
        
        debug!("Retrieving cover art for track URL: {}", track_url);
        
        // Use the existing cover_art function to get the image data
        let image_result = self.cover_art(track_url);
        
        // If we got an image and have a cache path, store it in the imagecache
        if let (Some((image_data, mime_type)), Some(path)) = (&image_result, cache_path) {
            // Store the image in the cache using store_image_from_data
            if let Err(e) = crate::helpers::imagecache::store_image_from_data(path, image_data.clone(), mime_type.clone()) {
                warn!("Failed to cache track cover art at '{}': {}", path, e);
            } else {
                debug!("Stored track cover art in cache at {}", path);
            }
        }
        
        image_result
    }

    /// Create artist objects from all album artist data
    ///
    /// This method scans all albums in the library, extracts all artist names
    /// from the album artists list, and creates Artist objects for each if they 
    /// don't already exist. It also updates the album-artist relationships.
    pub fn create_artists(&self) -> Result<usize, LibraryError> {
        debug!("Creating artist objects from album artist data");
        let start_time = Instant::now();
        
        let mut created_count = 0;
        
        // First, get a read lock on the albums to extract all artist names
        let albums = self.albums.read();
        
        // Collect all artist names from albums and their IDs
        let mut artist_names = HashSet::new();
        let mut album_artist_relations = Vec::new();
        
        // Go through all albums and collect artist names
        for album in albums.values() {
            // Extract artist names from the album's artists list
            {
                let album_artists = album.artists.lock();
                for artist_name in album_artists.iter() {
                    artist_names.insert(artist_name.clone());

                    // Store album-artist relationship for later
                    album_artist_relations.push((album.id.clone(), artist_name.clone()));
                }
            }
        }
        
        debug!("Found {} unique artist names in albums", artist_names.len());
        
        // Now, get a write lock on the artists collection to add new artists
        let mut artists = self.artists.write();
        
        // Get a write lock on the album_artists relationships
        let mut album_artists = self.album_artists.write();
        
        // Create a new artist object for each name that doesn't already exist
        for artist_name in artist_names {
            // Skip if the artist already exists
            if artists.contains_key(&artist_name) {
                continue;
            }
            
            // Create a unique ID for the artist based on the name
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            use crate::data::Identifier;
            
            let mut hasher = DefaultHasher::new();
            artist_name.hash(&mut hasher);
            let artist_id = hasher.finish();
            
            // Create a new Artist object
            let artist = Artist {
                id: Identifier::Numeric(artist_id),
                name: artist_name.clone(),
                is_multi: false,  // Default to false, can be updated later if needed
                metadata: None,
            };

            // An artist loads unenriched, always.
            //
            // This used to ask an injected enricher what was already known
            // about the name. Over HTTP that question was answered `None` by
            // contract -- it runs once per artist while the library loads and
            // may not do network I/O, and the client had nothing local to
            // answer from -- so the branch has been dead in every deployed
            // build since the seam became HTTP, and asking at all was the main
            // daemon calling the metadata daemon. What the sweep finds arrives
            // through `POST /api/library/mpd/enrichment` instead.
            //
            // An album artist always carries metadata, even empty: it is what a
            // client sees on the artist routes.
            let mut artist_with_metadata = artist;
            artist_with_metadata.metadata = Some(crate::data::ArtistMeta::new());

            artists.insert(artist_name.clone(), artist_with_metadata);
            created_count += 1;
        }
        
        // Update album-artist relationships
        for (album_id, artist_name) in album_artist_relations {
            // Get artist ID (if it exists)
            if let Some(artist) = artists.get(&artist_name) {
                // Add relationship between album and artist
                album_artists.add_mapping(album_id, artist.id.clone());
                
                // No longer adding album names to artist.albums since we removed that attribute
            }
        }
        
        let elapsed = start_time.elapsed();
        info!("Created {} new artists in {:?}", created_count, elapsed);
        
        Ok(created_count)
    }
    
    /// Get artists collection as Arc for direct updating
    pub fn get_artists_arc(&self) -> Arc<RwLock<HashMap<String, Artist>>> {
        self.artists.clone()
    }

    /// Get album by ID
    pub fn get_album_by_id(&self, id: &crate::data::Identifier) -> Option<Album> {
        if let Some(ampd) = self.ampd() {
            return self.with_album_fields(ampd.album(id).into_iter().collect()).pop();
        }
        let albums = self.albums.read();
        // The map is keyed by id, so this is normally one hash lookup. The
        // scan covers a map filled some other way.
        let found = albums
            .get(&id.to_string())
            .filter(|album| &album.id == id)
            .or_else(|| albums.values().find(|album| &album.id == id))?;
        let mut album_clone = found.clone();
        self.populate_calculated_album_fields(&mut album_clone);
        Some(album_clone)
    }

    /// Get albums by artist ID
    pub fn get_albums_by_artist_id(&self, artist_id: &crate::data::Identifier) -> Vec<Album> {
        if let Some(ampd) = self.ampd() {
            return self.with_album_fields(ampd.albums_of(artist_id));
        }
        let mut result = Vec::new();
        
        // The mapping is taken, copied and *released* before the album map.
        // Holding both -- mapping then albums -- is the inversion of the order
        // stated in `data::library`, and with `parking_lot`'s task-fair
        // `RwLock` a queued album-map writer turns it into a permanent
        // three-thread deadlock. The ids are a small set; the copy is cheaper
        // than the hazard.
        {
            let album_ids = self.album_artists.read().get_albums_for_artist(artist_id);

            let albums = self.albums.read();
            for album in albums.values() {
                if album_ids.contains(&album.id) {
                    let mut album_clone = album.clone();
                    self.populate_calculated_album_fields(&mut album_clone);
                    result.push(album_clone);
                }
            }
        }

        result
    }

    /// Count the albums attributed to an artist.
    ///
    /// Reads the album-artist mapping directly instead of materialising every
    /// album, which is what `get_albums_by_artist_id` has to do. The artist
    /// list endpoint asks this once per artist, so the difference is the
    /// difference between one map lookup and a pass over the whole library.
    pub fn album_count_for_artist(&self, artist_id: &crate::data::Identifier) -> usize {
        if let Some(ampd) = self.ampd() {
            return ampd.artist(artist_id).map_or(0, |(_, count)| count);
        }
        self.album_artists.read().count_albums_for_artist(artist_id)
    }

    /// Get albums by artist name
    pub fn get_albums_by_artist(&self, artist_name: &str) -> Vec<Album> {
        if self.ampd().is_some() {
            return self.get_artist_by_name(artist_name).map_or_else(Vec::new, |a| self.get_albums_by_artist_id(&a.id));
        }
        let mut result = Vec::new();
        
        // First get the artist by name to get the artist ID
        if let Some(artist) = self.get_artist_by_name(artist_name) {
            let artist_id = artist.id;
            
            // Released before the album map, for the reason given in
            // `get_albums_by_artist_id` above.
            {
                let album_ids = self.album_artists.read().get_albums_for_artist(&artist_id);

                let albums = self.albums.read();
                for album in albums.values() {
                    if album_ids.contains(&album.id) {
                        let mut album_clone = album.clone();
                        self.populate_calculated_album_fields(&mut album_clone);
                        result.push(album_clone);
                    }
                }
            }
        }
        
        result
    }

    /// Get album by artist and album name
    pub fn get_album_by_artist_and_name(&self, artist: &str, album: &str) -> Option<Album> {
        if let Some(ampd) = self.ampd() {
            return self.with_album_fields(ampd.album_named(artist, album).into_iter().collect()).pop();
        }
        // Implementation to find album by both artist and album name
        let albums = self.albums.read();
        let artist_lower = artist.to_lowercase();
        // Several albums can share a name, so every one with this name is a
        // candidate and the artist decides between them.
        let found = albums.values().find(|candidate| {
            candidate.name == album
                && candidate
                    .artists
                    .lock()
                    .iter()
                    .any(|a| a.to_lowercase() == artist_lower)
        })?;
        let mut album_clone = found.clone();
        self.populate_calculated_album_fields(&mut album_clone);
        Some(album_clone)
    }

    /// Get artist by name
    pub fn get_artist_by_name(&self, name: &str) -> Option<Artist> {
        if let Some(ampd) = self.ampd() {
            return ampd.artist_named(name).map(|artist| self.with_artist_fields(artist));
        }
        let artists = self.artists.read();
        let name_lower = name.to_lowercase();
        let found = artists.get(name)
            .or_else(|| {
                artists.iter()
                    .find(|(k, _)| k.to_lowercase() == name_lower)
                    .map(|(_, v)| v)
            })
            .cloned();
        if let Some(mut artist) = found {
            self.populate_calculated_artist_fields(&mut artist);
            Some(artist)
        } else {
            None
        }
    }    /// Get album cover art using the album's identifier
    /// 
    /// This function implements a multi-step approach to retrieve album cover art:
    /// 1. Check if the cover art is already in the image cache
    /// 2. Check if MPD delivers cover art via albumart command
    /// 3. If it doesn't, locate the directory of the album and look for local files
    /// 4. Attempt to extract cover art from music files in that directory
    /// 5. Try to save the extracted art as cover.jpg in the album directory
    /// 6. Store it in the imagecache for future requests
    /// 
    /// Returns a tuple of (binary data, mime-type) of the cover art if found, None otherwise
    pub fn get_album_cover(&self, id: &crate::data::Identifier) -> Option<(Vec<u8>, String)> {
        self.look_for_album_cover(id, &mut false)
    }

    /// Sets `certain` if nothing is found because the album has no cover, and
    /// not because the album is unknown or a server is away. Only ampd tells.
    fn look_for_album_cover(&self, id: &crate::data::Identifier, certain: &mut bool) -> Option<(Vec<u8>, String)> {
        // First, look up the album by its ID
        let album = self.get_album_by_id(id)?;
        debug!("Found album with ID {}: {}", id, album.name);

        // Get artist name to create a better identifier
        let artist_name = {
            let artists = album.artists.lock();
            if !artists.is_empty() { artists[0].clone() } else { "Unknown Artist".to_string() }
        };

        // Get album year if available from release_date
        let year = album.release_date.map(|date| date.year());
        
        // Step 1: Try to get the cover art from the image cache first
        if let Ok((data, mime_type)) = crate::helpers::imagecache::get_album_cover(&artist_name, &album.name, year) {
            debug!("Found album cover in image cache for {}", album.name);
            return Some((data, mime_type));
        }

        // Get the URI of the first song in the album
        let uri = {
            let tracks = album.tracks.lock();
            if let Some(first_track) = tracks.first() {
                first_track.uri.clone()
            } else {
                return None;
            }
        };

        if uri.is_none() {
            warn!("No URI found for album {}, probably empty", album.name);
            return None;
        }

        let uri = uri.as_deref().unwrap();
        debug!("Attempting to retrieve cover art for album {} using URI: {}", album.name, uri);

        // ampd looks in the folder and inside the files itself.
        if let Some(ampd) = self.ampd() {
            let (data, mime_type) = match ampd.cover(id) {
                Ok(found) => {
                    *certain = found.is_none();
                    found?
                }
                Err(e) => {
                    warn!("ampd: cannot read a cover: {}", e);
                    return None;
                }
            };
            let _ = crate::helpers::imagecache::store_album_cover(&artist_name, &album.name, year, data.clone(), mime_type.clone());
            return Some((data, mime_type));
        }
        
        // Step 2: Try MPD's albumart command
        if let Some((data, mime_type)) = self.cover_art(uri) {
            debug!("Successfully retrieved cover art from MPD for album: {}", album.name);
            
            // Store the cover art in the imagecache with artist and album name
            let _ = crate::helpers::imagecache::store_album_cover(
                &artist_name, 
                &album.name, 
                year, 
                data.clone(), 
                mime_type.clone()
            );
            
            return Some((data, mime_type));
        }
        
        debug!("MPD did not provide cover art, checking if extraction from audio files is enabled");
        
        // Check if cover art extraction from music files is enabled
        if !self.is_extract_coverart_enabled() {
            debug!("Cover art extraction from music files is disabled, skipping file extraction");
            
            // Fall back to the original track cover method
            debug!("Falling back to get_track_cover for album {}", album.name);
            
            // Try to get track cover
            if let Some((data, mime_type)) = self.get_track_cover(uri, None) {
                // Store in image cache with artist and album info for future requests
                let _ = crate::helpers::imagecache::store_album_cover(
                    &artist_name,
                    &album.name,
                    year,
                    data.clone(),
                    mime_type.clone()
                );
                
                return Some((data, mime_type));
            }
            
            return None;
        }
        
        debug!("Cover art extraction is enabled, attempting to extract from audio files");
        
        // Step 3: Find the directory of the album
        let album_dir = self.get_album_directory(uri);
        if let Some(dir_path) = album_dir {
            // Step 4: Try to extract cover art from music files in the directory
            if let Some((data, mime_type)) = self.extract_cover_from_music_files(&dir_path) {
                debug!("Successfully extracted cover art from music files for album: {}", album.name);
                
                // Step 5: Try to save as cover.jpg in album directory
                self.save_cover_to_album_dir(&dir_path, &data);
                
                // Step 6: Store in imagecache for future requests
                let _ = crate::helpers::imagecache::store_album_cover(
                    &artist_name,
                    &album.name,
                    year,
                    data.clone(),
                    mime_type.clone()
                );
                
                return Some((data, mime_type));
            }
        }
        
        // Fall back to the original track cover method in case all else fails
        debug!("Falling back to get_track_cover for album {}", album.name);
        
        // Try to get track cover
        if let Some((data, mime_type)) = self.get_track_cover(uri, None) {
            // Store in image cache with artist and album info for future requests
            let _ = crate::helpers::imagecache::store_album_cover(
                &artist_name,
                &album.name,
                year,
                data.clone(),
                mime_type.clone()
            );
            
            Some((data, mime_type))
        } else {
            None
        }
    }
    
    /// Extract the album directory from a track URI
    fn get_album_directory(&self, uri: &str) -> Option<String> {
        debug!("Extracting album directory from URI: {}", uri);
        // MPD URIs are typically relative paths to the music directory
        // We need to determine the music directory structure
        
        // Remove the filename from the URI to get the directory
        let uri_path = std::path::Path::new(uri);
        if let Some(parent) = uri_path.parent() {
            let parent_str = parent.to_string_lossy().to_string();
            if parent_str.is_empty() {
                debug!("Parent directory is empty, returning None");
                return None;
            }
            
            debug!("Extracted album directory: {}", parent_str);
            // Return the parent directory path
            return Some(parent_str);
        }
        
        debug!("No parent directory found, returning None");
        None
    }
    
    /// Find the album a track belongs to, given the track's URI
    ///
    /// Tracks of an album normally share one directory, so the directory of the
    /// album's first track is compared first - that only touches one track per
    /// album. Multi-disc albums keep their tracks in per-disc subdirectories, so
    /// a full scan of the track lists is used as a fallback.
    fn get_album_by_track_uri(&self, track_uri: &str) -> Option<Album> {
        if let Some(ampd) = self.ampd() {
            return ampd.album_of_track(track_uri);
        }
        let track_dir = self.get_album_directory(track_uri);

        let albums = self.albums.read();

        // The exact match goes first: in a flat folder, or with two albums in
        // one directory, "same directory as some album's first track" picks an
        // arbitrary album and with it the wrong cover.
        for album in albums.values() {
            let matches = {
                let tracks = album.tracks.lock();
                tracks.iter().any(|t| t.uri.as_deref() == Some(track_uri))
            };

            if matches {
                debug!("Track '{}' belongs to album '{}' (exact track match)", track_uri, album.name);
                return Some(album.clone());
            }
        }

        if let Some(ref dir) = track_dir {
            for album in albums.values() {
                let first_uri = {
                    let tracks = album.tracks.lock();
                    tracks.first().and_then(|t| t.uri.clone())
                };

                if let Some(first_uri) = first_uri {
                    if self.get_album_directory(&first_uri).as_ref() == Some(dir) {
                        debug!("Track '{}' belongs to album '{}' (same directory)", track_uri, album.name);
                        return Some(album.clone());
                    }
                }
            }
        }

        debug!("No album found containing track '{}'", track_uri);
        None
    }

    /// Extract cover art from music files in a directory
    fn extract_cover_from_music_files(&self, dir_path: &str) -> Option<(Vec<u8>, String)> {
        debug!("Extracting cover art from music files in directory: {}", dir_path);
        
        // Get the music directory from configuration or /etc/mpd.conf
        let mut base_paths = Vec::new();
        
        if let Some(music_dir) = self.controller.get_effective_music_directory() {
            debug!("Using configured music directory: {}", music_dir);
            base_paths.push(music_dir);
        }
        
        // Add fallback paths in case the configured path doesn't work
        base_paths.extend([
            "/var/lib/mpd/music".to_string(),   // Common default
            "/music".to_string(),               // Common mount point  
            "/home/mpd/music".to_string(),      // Another common path
            "/srv/music".to_string(),           // Another common path
            "".to_string(),                     // Use relative path as-is
        ]);
        
        for base_path in base_paths {
            let full_path = if base_path.is_empty() {
                dir_path.to_string()
            } else {
                format!("{}/{}", base_path, dir_path)
            };
            
            debug!("Trying extraction path: {}", full_path);
            
            // Check if this path exists before trying to extract
            if std::path::Path::new(&full_path).exists() {
                debug!("Path exists, attempting cover art extraction: {}", full_path);
                // Use the coverart helper to extract cover art from the directory
                let result = crate::helpers::local_coverart::extract_cover_from_music_files(&full_path);
                if result.is_some() {
                    debug!("Successfully extracted cover art from: {}", full_path);
                    return result;
                }
            } else {
                debug!("Path does not exist: {}", full_path);
            }
        }
        
        debug!("No valid path found for cover extraction");
        None
    }
    
    /// Save cover art to the album directory as cover.jpg
    fn save_cover_to_album_dir(&self, dir_path: &str, data: &[u8]) -> bool {
        // Get the music directory from configuration or /etc/mpd.conf
        let mut base_paths = Vec::new();
        
        if let Some(music_dir) = self.controller.get_effective_music_directory() {
            debug!("Using configured music directory for saving cover: {}", music_dir);
            base_paths.push(music_dir);
        }
        
        // Add fallback paths in case the configured path doesn't work
        base_paths.extend([
            "/var/lib/mpd/music".to_string(),   // Common default
            "/music".to_string(),               // Common mount point  
            "/home/mpd/music".to_string(),      // Another common path
            "/srv/music".to_string(),           // Another common path
            "".to_string(),                     // Use relative path as-is
        ]);
        
        for base_path in base_paths {
            let full_path = if base_path.is_empty() {
                dir_path.to_string()
            } else {
                format!("{}/{}", base_path, dir_path)
            };
            
            // Check if the parent directory exists before trying to save
            if std::path::Path::new(&full_path).exists() {
                debug!("Trying to save cover art to: {}", full_path);
                if crate::helpers::local_coverart::save_cover_to_dir(&full_path, data) {
                    return true;
                }
            }
        }
        
        false
    }
}

impl LibraryInterface for MPDLibrary {
    fn new() -> Self {
        debug!("Creating new MPDLibrary with default connection");
        // Create a new default MPDPlayerController
        let controller = Arc::new(MPDPlayerController::new());
        
        Self::with_connection("localhost", 6600, controller)
    }
    
    fn is_loaded(&self) -> bool {
        let loaded = self.library_loaded.lock();
        *loaded
    }

    fn library_version(&self) -> Option<String> {
        if let Some(ampd) = self.ampd() {
            return ampd.status().map(|s| s.version);
        }
        Some(self.library_version.token())
    }

    fn library_generation(&self) -> Option<String> {
        if let Some(ampd) = self.ampd() {
            return ampd.status().map(|s| s.generation);
        }
        Some(self.library_version.generation_token())
    }

    fn as_enrichment_sink(&self) -> Option<&dyn EnrichmentSink> {
        Some(self)
    }

    fn refresh_library(&self) -> Result<(), LibraryError> {
        let _one_at_a_time = self.refreshing.lock();
        match self.find_ampd() {
            Ok(Some((ampd, status))) => {
                self.use_ampd(ampd, status);
                return Ok(());
            }
            // ampd stays in use until something else has a library.
            Ok(None) => {}
            Err(e) if self.ampd().is_none() => {
                warn!("Not known whether this is ampd ({}); loading over the MPD protocol", e);
            }
            Err(e) => {
                self.controller.notify_database_update(None, None, None, Some(100.0));
                return Err(e);
            }
        }

        debug!("Refreshing MPD library data using MPDLibraryLoader");
        let start_time = Instant::now();
        
        // Use our MPDLibraryLoader to load albums, passing the controller reference
        let loader = super::libraryloader::MPDLibraryLoader::new(&self.hostname, self.port, self.controller.clone());
        
        // Get artist separators from the MPD configuration, if any
        let artist_separators = self.get_artist_separators();
        
        let result = match loader.load_albums_from_mpd(artist_separators) {
            Ok(albums) => {
                // Mark as not loaded during update
                *self.library_loaded.lock() = false;
                *self.ampd.write() = None;

                // Bump here too, not just at the end of this function. The
                // mutation actually starts now - reset_albums_for_reload() below,
                // then the insert loop, then create_artists() - and runs for
                // roughly a second on a large library. A conditional request
                // arriving in that window would otherwise still carry the
                // pre-refresh token, match it, and get a false 304 while the
                // server already holds different content. Bumping now means
                // such a request instead gets a 200 (a false miss, since the
                // rebuild isn't done yet either) and the closing bump makes
                // it revalidate once more - two false misses traded for the
                // one false hit this would otherwise allow.
                self.library_version.bump();

                // Reset loading progress to 0
                {
                    let mut progress = self.loading_progress.lock();
                    *progress = 0.0;
                }

                // Update albums collection
                {
                    let mut self_albums = self.albums.write();
                    // The one place the generation moves. Emptying this map is
                    // exactly what makes a batch of enrichment results computed
                    // against the old library unmergeable, so the clear and the
                    // bump are one operation rather than two lines that have to
                    // be kept together - see `reset_albums_for_reload`. It runs
                    // here, before the insert loop, and not at the end of the
                    // rebuild: a batch computed before the clear must be refused
                    // for the whole rebuild, not only once it finishes.
                    //
                    // Unlike the version, one bump is enough. The generation is
                    // not a validator anyone revalidates against; it only has to
                    // differ from the one a caller was handed before this point,
                    // and it does from here on.
                    self.reset_albums_for_reload(&mut self_albums);

                    self.insert_loaded_albums(&mut self_albums, albums);

                    debug!("Updated library with {} albums", self_albums.len());
                }

                // Create artists and update album-artist relationships
                if let Err(e) = self.create_artists() {
                    error!("Error creating artists: {}", e);
                }

                // Update progress. The loaded flag is set below, together with
                // the announcement that goes with it.
                {
                    let mut progress = self.loading_progress.lock();
                    *progress = 1.0;
                }
                // Second bump - see the one at the start of this Ok(albums)
                // arm. That one covers the mutation window that opens
                // before this point; this one covers the (much shorter)
                // window between it and now. Neither is redundant with the
                // other.
                self.library_version.bump();

                // Loaded, and announced as loaded. After the bump, so the
                // event names the version this load ends on - see
                // `mark_loaded_and_announce` for why the flag and the event
                // are one call.
                self.mark_loaded_and_announce();

                let total_time = start_time.elapsed();
                info!("Library load complete in {:.2?}", total_time);
                
                if self.enhance_metadata {
                    let albums = self.albums.clone();
                    // Nothing is fetched: over the MPD protocol that is slow,
                    // and it may write covers into the folders of the music.
                    crate::helpers::imageprewarm::prewarm_album_variants_in_background(
                        move || albums.read().values().cloned().collect(),
                        None,
                    );
                }
                
                Ok(())
            },
            Err(e) => {
                error!("Error loading MPD library: {}", e);
                Err(e)
            }
        };
        
        // Send an update_database notification of 100% before exiting, even in case of errors
        self.controller.notify_database_update(None, None, None, Some(100.0));
        
        result
    }
    
    fn counts(&self) -> crate::data::library::LibraryCounts {
        if let Some(ampd) = self.ampd() {
            return ampd.status().map_or_else(Default::default, |s| crate::data::library::LibraryCounts {
                albums: s.albums,
                artists: s.artists,
                tracks: s.tracks,
            });
        }
        // Counted under the read locks, without copying a single album.
        let albums = self.albums.read();
        crate::data::library::LibraryCounts {
            albums: albums.len(),
            artists: self.artists.read().len(),
            tracks: albums.values().map(|album| album.tracks.lock().len()).sum(),
        }
    }

    fn get_albums(&self) -> Vec<Album> {
        if let Some(ampd) = self.ampd() {
            return self.with_album_fields(ampd.albums().unwrap_or_else(|e| {
                warn!("{}", e);
                Vec::new()
            }));
        }
        let albums = self.albums.read();
        albums.values().cloned().map(|mut album| {
            self.populate_calculated_album_fields(&mut album);
            album
        }).collect()
    }
    
    fn list_artists(&self) -> Result<Vec<(Artist, usize)>, LibraryError> {
        if let Some(ampd) = self.ampd() {
            return Ok(ampd.artists()?.into_iter().map(|(a, count)| (self.with_artist_fields(a), count)).collect());
        }
        Ok(self
            .get_artists()
            .into_iter()
            .map(|artist| {
                let count = self.album_count_for_artist(&artist.id);
                (artist, count)
            })
            .collect())
    }

    fn list_albums(&self) -> Result<Vec<Album>, LibraryError> {
        match self.ampd() {
            Some(ampd) => Ok(self.with_album_fields(ampd.albums()?)),
            None => Ok(self.get_albums()),
        }
    }

    fn find_artist_fuzzy(&self, name: &str) -> Option<ArtistMatch> {
        let Some(ampd) = self.ampd() else {
            return best_artist_match(&self.get_artists(), name);
        };
        // Only a name that is not there needs the whole list.
        if let Some(artist) = self.get_artist_by_name(name) {
            return best_artist_match(&[artist], name);
        }
        let mut found = best_artist_match(&self.get_artists(), name)?;
        found.artist = self.with_artist_fields(ampd.artist(&found.artist.id)?.0);
        Some(found)
    }

    fn get_artist_by_mbid(&self, mbid: &str) -> Option<Artist> {
        if let Some(ampd) = self.ampd() {
            return ampd.artist_with_mbid(mbid).map(|artist| self.with_artist_fields(artist));
        }
        self.get_artists()
            .into_iter()
            .find(|artist| artist.metadata.as_ref().is_some_and(|meta| meta.mbid.iter().any(|id| id == mbid)))
    }

    fn get_artist_by_id(&self, id: &crate::data::Identifier) -> Option<Artist> {
        if let Some(ampd) = self.ampd() {
            return ampd.artist(id).map(|(artist, _)| self.with_artist_fields(artist));
        }
        self.get_artists().into_iter().find(|artist| &artist.id == id)
    }

    fn list_album_genres(&self) -> Result<Vec<String>, LibraryError> {
        match self.ampd() {
            Some(ampd) => ampd.list_genres(),
            None => Ok(self.get_raw_album_genres()),
        }
    }

    fn get_raw_album_genres(&self) -> Vec<String> {
        if let Some(ampd) = self.ampd() {
            return ampd.genres();
        }
        let genres: std::collections::BTreeSet<String> =
            self.albums.read().values().flat_map(|a| a.genres.iter().cloned()).collect();
        genres.into_iter().collect()
    }

    fn get_albums_by_genre(&self, genre: &str) -> Vec<Album> {
        if let Some(ampd) = self.ampd() {
            return self.with_album_fields(ampd.albums_of_genre(genre));
        }
        let wanted = genre.to_lowercase();
        self.get_albums()
            .into_iter()
            .filter(|a| {
                let cleaned = crate::helpers::genre_cleanup::clean_genres_global(a.genres.clone());
                cleaned.iter().any(|g| g.to_lowercase() == wanted)
            })
            .collect()
    }

    fn get_artists(&self) -> Vec<Artist> {
        if let Some(ampd) = self.ampd() {
            let artists = ampd.artists().unwrap_or_else(|e| {
                warn!("{}", e);
                Vec::new()
            });
            return artists.into_iter().map(|(a, _)| self.with_artist_fields(a)).collect();
        }
        let artists = self.artists.read();
        artists.values().cloned().map(|mut artist| {
            self.populate_calculated_artist_fields(&mut artist);
            artist
        }).collect()
    }
    
    fn get_album_by_artist_and_name(&self, artist: &str, album: &str) -> Option<Album> {
        self.get_album_by_artist_and_name(artist, album)
    }
    
    fn get_artist_by_name(&self, name: &str) -> Option<Artist> {
        self.get_artist_by_name(name)
    }
    
    fn get_album_by_id(&self, id: &crate::data::Identifier) -> Option<Album> {
        self.get_album_by_id(id)
    }
    
    fn album_count_for_artist(&self, artist_id: &crate::data::Identifier) -> usize {
        self.album_count_for_artist(artist_id)
    }

    fn get_albums_by_artist_id(&self, artist_id: &crate::data::Identifier) -> Vec<Album> {
        self.get_albums_by_artist_id(artist_id)
    }
    
    fn find_image(&self, identifier: String) -> Result<Option<(Vec<u8>, String)>, LibraryError> {
        let mut certain = false;
        let found = match identifier.strip_prefix("album:").and_then(|id| id.parse().ok()) {
            Some(id) => self.look_for_album_cover(&crate::data::Identifier::Numeric(id), &mut certain),
            None => self.get_image(identifier),
        };
        match found {
            None if !certain => Err(LibraryError::QueryError("no image found".to_string())),
            found => Ok(found),
        }
    }

    fn get_image(&self, identifier: String) -> Option<(Vec<u8>, String)> {
        debug!("Retrieving image for identifier: {}", identifier);
        
        // First check if the identifier is a URL-safe base64 encoded string that needs to be decoded
        if url_encoding::is_url_safe_base64(&identifier) {
            debug!("Detected URL-safe base64 encoded identifier: {}", identifier);
            
            if let Some(original_path) = url_encoding::decode_url_safe(&identifier) {
                debug!("Decoded base64 '{}' to path: {}", identifier, original_path);
                // Use the decoded path as the identifier
                return self.get_image(original_path);
            } else {
                warn!("Failed to decode base64 identifier: {}", identifier);
                return None;
            }
        }
        
        // Check if the identifier starts with "album:"
        if let Some(album_id_str) = identifier.strip_prefix("album:") {
            debug!("Detected album identifier: {}", album_id_str);
            
            // Parse the album ID as a numeric ID (MPD only supports numeric IDs)
            match album_id_str.parse::<u64>() {
                Ok(album_id_num) => {
                    let album_id = crate::data::Identifier::Numeric(album_id_num);
                    debug!("Parsed album ID: {}", album_id);
                    
                    // Use get_album_cover to retrieve the image
                    return self.get_album_cover(&album_id);
                },
                Err(e) => {
                    warn!("Failed to parse album ID '{}' as a number: {}", album_id_str, e);
                    return None;
                }
            }
        }
        
        // An `artist:` identifier never reaches here: `api::library::get_image`
        // answers it with a 302 to `/coverart/artist/<b64>/image` before asking
        // any library. Artist art is downloaded from providers and kept in the
        // metadata side's artist store, none of which is in this daemon, and
        // fetching it across the seam is what the one-way rule forbids. A
        // caller that reaches this function directly with one gets the
        // fallthrough below, which finds no such track and answers `None`.
        
        // If we've reached here, the identifier format wasn't recognized
        // As a fallback, assume the identifier is a track URL
        debug!("Treating identifier as track URL: {}", identifier);
        
        // Use get_track_cover with the identifier as a URL
        if let Some(result) = self.get_track_cover(&identifier, None) {
            debug!("Successfully retrieved image for track URL: {}", identifier);
            return Some(result);
        }

        // The track itself carries no cover art: MPD found neither an embedded
        // picture nor a cover file next to it. The album it belongs to may still
        // have one - typically fetched from an online source and kept in the
        // image cache - so fall back to the album cover before giving up.
        debug!("No image found for track URL: {}, falling back to the album cover", identifier);

        let album = self.get_album_by_track_uri(&identifier)?;
        let result = self.get_album_cover(&album.id);

        if result.is_some() {
            debug!("Retrieved album cover for track URL '{}' via album '{}'", identifier, album.name);
        } else {
            debug!("No album cover available for track URL '{}' either", identifier);
        }

        result
    }

    fn force_update(&self) -> bool {
        use std::io::{Write, BufRead, BufReader};
        use std::net::TcpStream;
        
        debug!("Sending update command to MPD server at {}:{}", self.hostname, self.port);
        
        // Connect to MPD server
        match TcpStream::connect(format!("{}:{}", self.hostname, self.port)) {
            Ok(stream) => {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                
                // Read the welcome message
                let mut welcome = String::new();
                if reader.read_line(&mut welcome).is_err() {
                    error!("Failed to read welcome message from MPD");
                    return false;
                }
                
                if !welcome.starts_with("OK") {
                    error!("Unexpected welcome message from MPD: {}", welcome);
                    return false;
                }
                
                // Send update command to rescan the library
                match writer.write_all(b"update\n") {
                    Ok(_) => {
                        // Read the response
                        let mut response = String::new();
                        if reader.read_line(&mut response).is_err() {
                            error!("Failed to read response from MPD");
                            return false;
                        }
                        
                        // Check if the response contains the update ID
                        if response.starts_with("updating_db:") {
                            debug!("MPD update command accepted: {}", response.trim());
                            true
                        } else if response == "OK\n" {
                            // Some MPD servers might just respond with OK
                            debug!("MPD update command accepted with OK response");
                            true
                        } else {
                            error!("Unexpected response from MPD update command: {}", response.trim());
                            false
                        }
                    },
                    Err(e) => {
                        error!("Failed to send update command to MPD: {}", e);
                        false
                    }
                }
            },
            Err(e) => {
                error!("Failed to connect to MPD server: {}", e);
                false
            }
        }
    }

    fn get_meta_keys(&self) -> Vec<String> {
        vec![
            "memory_usage".to_string(),
            "album_count".to_string(),
            "artist_count".to_string(),
            "track_count".to_string(),
            "hostname".to_string(),
            "port".to_string(),
            "library_loaded".to_string(),
            "loading_progress".to_string(),
            "enhance_metadata".to_string(),
        ]
    }

    fn get_metadata_value(&self, key: &str) -> Option<String> {
        match key {
            "memory_usage" => {
                use crate::helpers::memory_report::MemoryUsage;
                
                // Create memory usage tracker
                let mut usage = MemoryUsage::new();
                
                // Calculate size of albums and tracks
                {
                    let albums = self.albums.read();
                    usage.album_count = albums.len();

                    for album in albums.values() {
                        usage.albums_memory += MemoryUsage::calculate_album_memory(album);
                        usage.tracks_memory += MemoryUsage::calculate_tracks_memory(&album.tracks);

                        // Count tracks
                        let tracks = album.tracks.lock();
                        usage.track_count += tracks.len();
                    }
                }
                
                // Calculate size of artists
                {
                    let artists = self.artists.read();
                    usage.artist_count = artists.len();
                    for artist in artists.values() {
                        usage.artists_memory += MemoryUsage::calculate_artist_memory(artist);
                    }
                }
                
                // Calculate album-artist relationships
                {
                    let album_artists = self.album_artists.read();
                    usage.album_artists_count = album_artists.len();
                    usage.overhead_memory += album_artists.memory_usage();
                }
                
                // Log the stats for debugging/monitoring
                usage.log_stats();
                
                // Return as JSON
                Some(serde_json::to_string_pretty(&serde_json::json!({
                    "name": "MPDLibrary",
                    "total_memory": usage.total(),
                    "total_memory_human": MemoryUsage::format_size(usage.total()),
                    "components": {
                        "artists": {
                            "count": usage.artist_count,
                            "memory": usage.artists_memory,
                            "memory_human": MemoryUsage::format_size(usage.artists_memory)
                        },
                        "albums": {
                            "count": usage.album_count,
                            "memory": usage.albums_memory,
                            "memory_human": MemoryUsage::format_size(usage.albums_memory)
                        },
                        "tracks": {
                            "count": usage.track_count,
                            "memory": usage.tracks_memory,
                            "memory_human": MemoryUsage::format_size(usage.tracks_memory)
                        },
                        "album_artist_mappings": {
                            "count": usage.album_artists_count,
                            "memory": usage.overhead_memory,
                            "memory_human": MemoryUsage::format_size(usage.overhead_memory)
                        }
                    }
                })).unwrap_or_else(|_| "{}".to_string()))
            },
            "album_count" => {
                Some(self.counts().albums.to_string())
            },
            "artist_count" => {
                Some(self.counts().artists.to_string())
            },
            "track_count" => {
                Some(self.counts().tracks.to_string())
            },
            "hostname" => Some(self.hostname.clone()),
            "port" => Some(self.port.to_string()),
            "library_loaded" => {
                let loaded = self.library_loaded.lock();
                Some(loaded.to_string())
            },
            "loading_progress" => {
                let progress = self.loading_progress.lock();
                Some(progress.to_string())
            },
            "enhance_metadata" => Some(self.enhance_metadata.to_string()),
            _ => None,
        }
    }
    
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn supports_delete(&self) -> bool {
        !self.controller.get_library_read_only()
    }

    fn delete_album(&self, album_id: &crate::data::Identifier) -> Result<(), crate::data::library::LibraryError> {
        use std::collections::HashSet;
        use std::path::PathBuf;

        let album = self.get_album_by_id(album_id)
            .ok_or_else(|| crate::data::library::LibraryError::QueryError(
                format!("Album not found: {:?}", album_id)
            ))?;

        let music_dir = self.controller.get_effective_music_directory()
            .ok_or_else(|| crate::data::library::LibraryError::InternalError(
                "Music directory not configured".to_string()
            ))?;

        let mut dirs_to_clean: HashSet<PathBuf> = HashSet::new();
        let tracks = album.tracks.lock();
        for track in tracks.iter() {
            if let Some(uri) = &track.uri {
                // Stream URLs and anything else that is not a file below the
                // music directory are not ours to unlink.
                let Some(full_path) = path_inside_music_dir(&music_dir, uri) else {
                    warn!("Not deleting {:?}: not a path inside the music directory", uri);
                    continue;
                };
                if let Some(parent) = full_path.parent() {
                    dirs_to_clean.insert(parent.to_path_buf());
                }
                if let Err(e) = std::fs::remove_file(&full_path) {
                    error!("Failed to delete track {:?}: {}", full_path, e);
                    return Err(crate::data::library::LibraryError::InternalError(
                        format!("Failed to delete file: {}", e)
                    ));
                }
                info!("Deleted track file: {:?}", full_path);
            }
        }
        drop(tracks);

        // Remove now-empty album directories
        for dir in &dirs_to_clean {
            match dir.read_dir() {
                Ok(mut entries) => {
                    if entries.next().is_none() {
                        if let Err(e) = std::fs::remove_dir(dir) {
                            warn!("Could not remove empty directory {:?}: {}", dir, e);
                        } else {
                            info!("Removed empty album directory: {:?}", dir);
                        }
                    }
                }
                Err(e) => warn!("Could not read directory {:?}: {}", dir, e),
            }
        }

        self.force_update();
        self.library_version.bump();
        Ok(())
    }

    fn delete_track(&self, track_uri: &str) -> Result<(), crate::data::library::LibraryError> {
        let music_dir = self.controller.get_effective_music_directory()
            .ok_or_else(|| crate::data::library::LibraryError::InternalError(
                "Music directory not configured".to_string()
            ))?;

        let full_path = path_inside_music_dir(&music_dir, track_uri)
            .ok_or_else(|| crate::data::library::LibraryError::QueryError(
                format!("Not a path inside the music directory: {:?}", track_uri)
            ))?;
        std::fs::remove_file(&full_path)
            .map_err(|e| crate::data::library::LibraryError::InternalError(
                format!("Failed to delete file {:?}: {}", full_path, e)
            ))?;

        info!("Deleted track file: {:?}", full_path);
        self.force_update();
        self.library_version.bump();
        Ok(())
    }
}

impl EnrichmentSink for MPDLibrary {
    /// Merge one batch of enrichment results into the loaded library.
    ///
    /// The merge itself is `data::library::apply_batch`, shared with every
    /// other backend. What is MPD's alone is the version: one bump for a batch
    /// that changed anything, none for a batch that changed nothing, and the
    /// resulting version handed back so the caller can record it as seen.
    fn apply(&self, batch: EnrichmentBatch) -> Result<Applied, EnrichmentError> {
        // ampd follows the same rules, and keeps the result over a restart.
        if let Some(ampd) = self.ampd() {
            return ampd.apply(&batch);
        }

        // A batch that names a generation is claiming to have been computed
        // against that generation of this library; applying it after a reload
        // would write results for albums and artists that are gone. The check
        // itself is `data::library::check_generation`, shared so that no two
        // backends can disagree about when a batch is refused.
        check_generation(&batch, self.library_generation())?;

        // `WithEmptyMetadata`: an album artist this library holds always
        // carries an `ArtistMeta`, empty if nothing is known, which is what
        // `create_artists` does and what the artist routes serve. An artist a
        // split creates has to look the same as one a load creates.
        let (mut applied, changed) = apply_batch(
            &self.albums,
            &self.artists,
            &self.album_artists,
            NewArtist::WithEmptyMetadata,
            &batch,
        );
        if changed {
            self.library_version.bump();
        }
        applied.library_version = self.library_version();
        Ok(applied)
    }
}

impl MPDLibrary {
    /// Get the effective music directory from the controller
    pub fn get_music_directory(&self) -> Option<String> {
        self.controller.get_effective_music_directory()
    }
    
    /// Get lyrics for a song by its file path/URL
    /// 
    /// This method looks for .lrc files alongside the music files in the MPD music directory.
    /// The LRC file should have the same name as the music file but with .lrc extension.
    pub fn get_lyrics_by_url(&self, file_path: &str) -> crate::helpers::lyrics::LyricsResult<crate::helpers::lyrics::LyricsContent> {
        // Get the music directory from the controller
        let music_directory = self.controller.get_effective_music_directory()
            .unwrap_or_else(|| "/var/lib/mpd/music".to_string());
        
        // Create an MPD lyrics provider
        let provider = crate::helpers::lyrics::MPDLyricsProvider::new(music_directory);
        
        // Use the provider to get lyrics
        provider.get_lyrics_by_url(file_path)
    }
    
    /// Get lyrics for a song by its ID in the MPD database
    /// 
    /// This method retrieves the song information from MPD and then looks for lyrics.
    /// Currently simplified - for full implementation, we'd need to match queue songs with IDs.
    pub fn get_lyrics_by_id(&self, song_id: &str) -> crate::helpers::lyrics::LyricsResult<crate::helpers::lyrics::LyricsContent> {
        // For now, return NotFound as the implementation would be complex
        // In a full implementation, we'd need to query the current queue and match song IDs
        log::debug!("Lyrics lookup by song ID not yet fully implemented for MPD: {}", song_id);
        Err(crate::helpers::lyrics::LyricsError::NotFound)
    }
    
    /// Get lyrics for a song by metadata (artist, title, etc.)
    /// 
    /// This is a convenience method that attempts to find the song in the library
    /// and then get lyrics for it. Currently not implemented as it would require
    /// searching through all tracks to find matching metadata.
    pub fn get_lyrics_by_metadata(&self, lookup: &crate::helpers::lyrics::LyricsLookup) -> crate::helpers::lyrics::LyricsResult<crate::helpers::lyrics::LyricsContent> {
        // For now, return NotFound as we'd need to implement track search by metadata
        log::debug!("Lyrics lookup by metadata not yet implemented for MPD: {} - {}", lookup.artist, lookup.title);
        Err(crate::helpers::lyrics::LyricsError::NotFound)
    }
}

/// Quote `arg` as one MPD protocol argument: wrapped in double quotes with
/// `\` and `"` escaped. `None` if it contains a line break, which no quoting
/// can carry and which would otherwise start a second command.
fn mpd_quote_argument(arg: &str) -> Option<String> {
    if arg.contains(['\n', '\r']) {
        return None;
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for c in arg.chars() {
        if c == '"' || c == '\\' {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    Some(quoted)
}

/// Resolve an MPD song URI to a file below `music_dir`.
///
/// `None` unless the URI is a plain relative path: an absolute path would
/// replace the base in `Path::join`, and a `..` component would climb out of
/// it. Both arrive from HTTP on the delete routes.
fn path_inside_music_dir(music_dir: &str, uri: &str) -> Option<std::path::PathBuf> {
    use std::path::{Component, Path};

    if uri.is_empty() || uri.contains('\0') {
        return None;
    }
    let relative = Path::new(uri);
    if !relative.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(Path::new(music_dir).join(relative))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{Identifier, PlayerEvent, Track};

    /// Build an empty library plus a bare album carrying the given id.
    fn empty_library() -> MPDLibrary {
        let controller = Arc::new(MPDPlayerController::with_connection("localhost", 6600));
        MPDLibrary::with_connection("localhost", 6600, controller)
    }

    fn bare_album(name: &str, id: u64) -> Album {
        Album {
            id: Identifier::Numeric(id),
            name: name.to_string(),
            artists: Arc::new(Mutex::new(Vec::new())),
            artists_flat: None,
            release_date: None,
            tracks: Arc::new(Mutex::new(Vec::new())),
            tracks_count: None,
            cover_art: None,
            uri: None,
            genres: Vec::new(),
        }
    }

    /// Register `count` albums against `artist_id`, plus one album belonging to
    /// somebody else so a count that ignores the mapping would be caught.
    fn library_with_albums_for(artist_id: &Identifier, count: u64) -> MPDLibrary {
        let library = empty_library();
        {
            let mut albums = library.albums.write();
            let mut mapping = library.album_artists.write();
            for i in 0..count {
                let album = bare_album(&format!("Album {}", i), i);
                mapping.add_mapping(album.id.clone(), artist_id.clone());
                albums.insert(album.name.clone(), album);
            }
            let other = bare_album("Someone Else", 9_999);
            mapping.add_mapping(other.id.clone(), Identifier::Numeric(4_242));
            albums.insert(other.name.clone(), other);
        }
        library
    }

    /// The artist list endpoint needs one album count per artist. Deriving it by
    /// materialising every album of that artist made the endpoint O(artists x
    /// albums); the count has to come from the album-artist mapping instead.
    #[test]
    fn album_count_for_artist_matches_the_albums_listed_for_that_artist() {
        let artist_id = Identifier::Numeric(7);
        let library = library_with_albums_for(&artist_id, 3);

        assert_eq!(library.album_count_for_artist(&artist_id), 3);
        assert_eq!(
            library.album_count_for_artist(&artist_id),
            library.get_albums_by_artist_id(&artist_id).len()
        );
    }

    #[test]
    fn album_count_for_artist_is_zero_for_an_artist_with_no_albums() {
        let library = library_with_albums_for(&Identifier::Numeric(7), 3);

        assert_eq!(library.album_count_for_artist(&Identifier::Numeric(123)), 0);
    }

    /// The trait method is what the API actually calls, so the override has to
    /// be reachable through `LibraryInterface`, not just as an inherent method.
    #[test]
    fn album_count_for_artist_is_reachable_through_the_trait() {
        let artist_id = Identifier::Numeric(7);
        let library = library_with_albums_for(&artist_id, 3);

        assert_eq!(
            <MPDLibrary as LibraryInterface>::album_count_for_artist(&library, &artist_id),
            3
        );
    }

    /// Build a library with a single album whose tracks live at the given URIs.
    fn library_with_album(album_name: &str, track_uris: &[&str]) -> (MPDLibrary, Identifier) {
        let controller = Arc::new(MPDPlayerController::with_connection("localhost", 6600));
        let library = MPDLibrary::with_connection("localhost", 6600, controller);

        let album_id = Identifier::Numeric(4242);
        let tracks: Vec<Track> = track_uris
            .iter()
            .enumerate()
            .map(|(i, uri)| Track {
                id: None,
                disc_number: None,
                track_number: Some(i as u16 + 1),
                name: format!("Track {}", i + 1),
                artist: None,
                uri: Some(uri.to_string()),
            })
            .collect();

        let album = Album {
            id: album_id.clone(),
            name: album_name.to_string(),
            artists: Arc::new(Mutex::new(vec!["Some Artist".to_string()])),
            artists_flat: None,
            release_date: None,
            tracks: Arc::new(Mutex::new(tracks)),
            tracks_count: None,
            cover_art: None,
            uri: None,
            genres: Vec::new(),
        };

        library.albums.write().insert(album_name.to_string(), album);
        (library, album_id)
    }

    /// A track is resolved to its album via the directory it sits in. This is the
    /// common case: every track of an album shares one folder.
    #[test]
    fn test_album_lookup_by_track_uri_uses_directory() {
        let (library, album_id) = library_with_album(
            "The Rock: Original Motion Picture Score",
            &[
                "music/Nick Glennie-Smith/[1996] The Rock/01 Hummell Gets the Rockets.wav",
                "music/Nick Glennie-Smith/[1996] The Rock/08 The Chase.wav",
            ],
        );

        let found = library
            .get_album_by_track_uri("music/Nick Glennie-Smith/[1996] The Rock/08 The Chase.wav")
            .expect("track in a known album directory should resolve to that album");
        assert_eq!(found.id, album_id);
    }

    /// Multi-disc albums keep their tracks in per-disc subdirectories, so the
    /// directory of a disc-2 track differs from the directory of the first track.
    /// The lookup must still find the album.
    #[test]
    fn test_album_lookup_by_track_uri_handles_disc_subdirectories() {
        let (library, album_id) = library_with_album(
            "A Double Album",
            &[
                "music/Some Artist/A Double Album/CD1/01 First.flac",
                "music/Some Artist/A Double Album/CD2/03 Third.flac",
            ],
        );

        let found = library
            .get_album_by_track_uri("music/Some Artist/A Double Album/CD2/03 Third.flac")
            .expect("track on a second disc should still resolve to its album");
        assert_eq!(found.id, album_id);
    }

    /// A track that belongs to no known album must not be matched to one.
    #[test]
    fn test_album_lookup_by_track_uri_unknown_track() {
        let (library, _) = library_with_album(
            "A Known Album",
            &["music/Some Artist/A Known Album/01 First.flac"],
        );

        assert!(library
            .get_album_by_track_uri("music/Other Artist/Other Album/01 Other.flac")
            .is_none());
    }

    fn test_album(id: &str, name: &str, artist: &str) -> Album {
        Album {
            id: Identifier::String(id.to_string()),
            name: name.to_string(),
            artists: Arc::new(Mutex::new(vec![artist.to_string()])),
            artists_flat: None,
            release_date: None,
            tracks: Arc::new(Mutex::new(Vec::new())),
            tracks_count: None,
            cover_art: None,
            uri: None,
            genres: Vec::new(),
        }
    }

    fn test_artist(name: &str) -> Artist {
        Artist {
            id: Identifier::String(name.to_string()),
            name: name.to_string(),
            is_multi: false,
            metadata: None,
        }
    }

    /// The in-place count has to agree with what counting the handed-out
    /// copies gives, which is what the trait's default does.
    #[test]
    fn counts_match_the_albums_artists_and_tracks_handed_out() {
        let first = test_album("1", "First", "A");
        first.tracks.lock().push(crate::data::Track::with_name("one".to_string()));
        first.tracks.lock().push(crate::data::Track::with_name("two".to_string()));
        let second = test_album("2", "Second", "B");
        second.tracks.lock().push(crate::data::Track::with_name("three".to_string()));
        let lib = library_with(vec![first, second], vec![test_artist("A"), test_artist("B"), test_artist("C")]);

        let counts = lib.counts();

        assert_eq!((counts.albums, counts.artists, counts.tracks), (2, 3, 3));
        let albums = lib.get_albums();
        assert_eq!(counts.albums, albums.len());
        assert_eq!(counts.artists, lib.get_artists().len());
        assert_eq!(counts.tracks, albums.iter().map(|a| a.tracks.lock().len()).sum::<usize>());
    }

    /// Two artists with an album of the same name: both have to survive the
    /// load, and each lookup has to hand back the right one.
    #[test]
    fn albums_sharing_a_name_are_all_kept_and_told_apart() {
        let lib = empty_library();
        {
            let mut map = lib.albums.write();
            lib.insert_loaded_albums(
                &mut map,
                vec![
                    test_album("1", "Greatest Hits", "Queen"),
                    test_album("2", "Greatest Hits", "ABBA"),
                    test_album("3", "Arrival", "ABBA"),
                ],
            );
        }

        assert_eq!(lib.albums.read().len(), 3, "no album may replace another");
        assert_eq!(lib.counts().albums, 3);

        let queen = lib.get_album_by_artist_and_name("queen", "Greatest Hits").expect("Queen's album");
        assert_eq!(queen.id, Identifier::String("1".into()));
        let abba = lib.get_album_by_artist_and_name("ABBA", "Greatest Hits").expect("ABBA's album");
        assert_eq!(abba.id, Identifier::String("2".into()));
        assert!(lib.get_album_by_artist_and_name("Queen", "Arrival").is_none());

        for id in ["1", "2", "3"] {
            let id = Identifier::String(id.into());
            assert_eq!(lib.get_album_by_id(&id).expect("album by id").id, id);
        }
        assert!(lib.get_album_by_id(&Identifier::String("4".into())).is_none());
    }

    /// Maps filled by name (older callers, test fixtures) are still searched.
    #[test]
    fn an_album_is_found_by_id_whatever_key_it_was_stored_under() {
        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        let id = Identifier::String("1".into());
        assert_eq!(lib.get_album_by_id(&id).expect("album by id").name, "Abbey Road");
    }

    /// A library holding exactly the given albums, plus the given artists.
    fn library_with(albums: Vec<Album>, artists: Vec<Artist>) -> MPDLibrary {
        let lib = empty_library();
        {
            let mut map = lib.albums.write();
            for album in albums {
                map.insert(album.name.clone(), album);
            }
            let mut map = lib.artists.write();
            for artist in artists {
                map.insert(artist.name.clone(), artist);
            }
        }
        lib
    }

    fn album_genres(id: &str, genres: &[&str]) -> acr_types::enrichment::AlbumGenres {
        acr_types::enrichment::AlbumGenres {
            id: id.into(),
            genres: genres.iter().map(|g| g.to_string()).collect(),
        }
    }

    /// One batch is one bump, however many entries it carries and however many
    /// of them repeat: a bump is what invalidates every client's cached list.
    #[test]
    fn an_enrichment_batch_sets_genres_and_bumps_the_version_once() {
        let lib = empty_library();
        lib.albums
            .write()
            .insert("Abbey Road".into(), test_album("1", "Abbey Road", "The Beatles"));
        let before = lib.library_version();

        let applied = lib
            .apply(EnrichmentBatch {
                library_generation: lib.library_generation(),
                artists: vec![],
                albums: vec![
                    acr_types::enrichment::AlbumGenres {
                        id: "1".into(),
                        genres: vec!["rock".into()],
                    },
                    acr_types::enrichment::AlbumGenres {
                        id: "1".into(),
                        genres: vec!["rock".into()],
                    },
                ],
            })
            .unwrap();

        assert_eq!(applied.albums, 1);
        assert_ne!(lib.library_version(), before);
        assert_eq!(lib.albums.read()["Abbey Road"].genres, vec!["rock"]);
        assert_eq!(
            applied.library_version,
            lib.library_version(),
            "the caller is handed the version its batch produced"
        );
    }

    /// A batch computed against a library that has since reloaded is refused
    /// rather than merged into whatever is loaded now, and the refusal names
    /// the generation the caller would have to recompute against.
    #[test]
    fn a_batch_naming_an_older_generation_is_refused() {
        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        let err = lib
            .apply(EnrichmentBatch {
                library_generation: Some("stale".into()),
                albums: vec![album_genres("1", &["rock"])],
                ..Default::default()
            })
            .expect_err("a batch computed against another library must not be merged");

        assert_eq!(
            err,
            EnrichmentError::Stale {
                current_generation: lib.library_generation()
            }
        );
        assert!(
            lib.albums.read()["Abbey Road"].genres.is_empty(),
            "and nothing in it was written"
        );
    }

    /// The point of the generation: an enrichment write does not move it,
    /// though it does move the version, which is what a client revalidates
    /// against. Were it otherwise, every sweep would refuse its own second
    /// batch.
    #[test]
    fn a_merge_moves_the_version_but_not_the_generation() {
        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        let generation = lib.library_generation().unwrap();
        let before_version = lib.library_version().unwrap();

        lib.apply(EnrichmentBatch {
            library_generation: Some(generation.clone()),
            albums: vec![album_genres("1", &["rock"])],
            ..Default::default()
        })
        .expect("a batch naming the current generation is applied");

        assert_eq!(
            lib.library_generation().unwrap(),
            generation,
            "a merge is not a reload"
        );
        assert_ne!(
            lib.library_version().unwrap(),
            before_version,
            "but it is still a change clients can see"
        );
    }

    /// The regression the generation exists for, through the library's own
    /// sink. Both halves of a sweep name the generation the sweep started with,
    /// and neither may be refused because of the other's version bump. Before
    /// the generation, the second batch here was refused and album genres
    /// stopped after one batch on any library that also had artists.
    #[test]
    fn both_halves_of_one_sweep_are_applied_to_a_library_with_artists_and_albums() {
        let lib = library_with(
            vec![test_album("1", "Abbey Road", "The Beatles")],
            vec![test_artist("The Beatles")],
        );
        let generation = lib.library_generation().unwrap();

        let artists = lib
            .apply(EnrichmentBatch {
                library_generation: Some(generation.clone()),
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "The Beatles".into(),
                    genres: vec!["rock".into()],
                    ..Default::default()
                }],
                ..Default::default()
            })
            .expect("the artist sweep's batch is applied");
        assert_eq!(artists.artists, 1);

        let albums = lib
            .apply(EnrichmentBatch {
                // The same generation, because the sweep was started with it
                // and a merge does not move it.
                library_generation: Some(generation),
                albums: vec![album_genres("1", &["rock"])],
                ..Default::default()
            })
            .expect("the album sweep must not be refused because of the artist sweep");
        assert_eq!(albums.albums, 1);

        assert_eq!(lib.albums.read()["Abbey Road"].genres, vec!["rock"]);
        assert_eq!(
            lib.artists.read()["The Beatles"]
                .metadata
                .as_ref()
                .unwrap()
                .genres,
            vec!["rock"]
        );
    }

    /// A batch that names no generation is a caller with no way to know which
    /// library it was answering about: applied as it arrives.
    #[test]
    fn a_batch_without_a_generation_is_applied() {
        let lib = empty_library();
        lib.albums
            .write()
            .insert("Abbey Road".into(), test_album("1", "Abbey Road", "The Beatles"));

        let applied = lib
            .apply(EnrichmentBatch {
                library_generation: None,
                artists: vec![],
                albums: vec![album_genres("1", &["rock"])],
            })
            .unwrap();

        assert_eq!(applied.albums, 1);
    }

    /// A batch that changes nothing must not move the version: every client
    /// holding a cached list would revalidate for no new content.
    #[test]
    fn a_batch_that_changes_nothing_does_not_bump_the_version() {
        let lib = empty_library();
        let before = lib.library_version();

        let applied = lib
            .apply(EnrichmentBatch {
                library_generation: lib.library_generation(),
                artists: vec![],
                albums: vec![album_genres("no such album", &["rock"])],
            })
            .unwrap();

        assert_eq!(applied.albums, 0);
        assert_eq!(lib.library_version(), before);
    }

    #[test]
    fn an_artist_summary_replaces_mbid_multi_and_genres() {
        let lib = empty_library();
        lib.artists
            .write()
            .insert("Simon & Garfunkel".into(), test_artist("Simon & Garfunkel"));

        lib.apply(EnrichmentBatch {
            library_generation: lib.library_generation(),
            artists: vec![acr_types::enrichment::ArtistSummary {
                name: "Simon & Garfunkel".into(),
                mbid: vec!["a".into(), "b".into()],
                is_multi: true,
                genres: vec!["folk".into()],
                thumb_url: vec!["/api/coverart/artist/YWJj/image".into()],
                split_into: None,
                ..Default::default()
            }],
            albums: vec![],
        })
        .unwrap();

        let artists = lib.artists.read();
        let a = &artists["Simon & Garfunkel"];
        assert!(a.is_multi);
        assert_eq!(a.metadata.as_ref().unwrap().mbid, vec!["a", "b"]);
        assert_eq!(a.metadata.as_ref().unwrap().genres, vec!["folk"]);
        assert_eq!(
            a.metadata.as_ref().unwrap().thumb_url,
            vec!["/api/coverart/artist/YWJj/image"],
            "the artist list route serves this field out of the map"
        );
    }

    // Two tests stood here and went with `request_enrichment`: one that it
    // offered every artist and only albums without genres, and one that a
    // daemon with no enricher installed still loaded its library. Both were
    // about a hand-out to an injected enricher that no longer exists -- there
    // is no injection point and nothing to install. The list they asserted on
    // is built by the metadata side now, out of the same two routes, and
    // `audiocontrol_metadata::library_puller` tests it there.

    #[test]
    fn a_fresh_library_reports_a_version() {
        let lib = MPDLibrary::new();
        // Some(_) rather than None: MPD opts in, unlike the trait default.
        assert!(lib.library_version().is_some());
        assert!(lib.library_generation().is_some());
        assert!(
            <MPDLibrary as LibraryInterface>::as_enrichment_sink(&lib).is_some(),
            "the enrichment route reaches the sink through the trait, not a downcast"
        );
    }

    /// The reload step itself, both halves of it.
    ///
    /// `refresh_library` needs a live MPD, so the *call* to this from inside it
    /// cannot be tested; the operation can, and this is what makes the pairing
    /// structural rather than a convention. Either half missing is a silent bug
    /// — see `reset_albums_for_reload` — so both are asserted here, and a
    /// version of this method that did only one of the two fails this test.
    #[test]
    fn resetting_the_albums_for_a_reload_empties_them_and_moves_the_generation() {
        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        let before = lib.library_generation().unwrap();

        {
            let mut albums = lib.albums.write();
            lib.reset_albums_for_reload(&mut albums);
        }

        assert!(
            lib.albums.read().is_empty(),
            "the album map is emptied for the rebuild"
        );
        assert_ne!(
            lib.library_generation().unwrap(),
            before,
            "and the library is marked reloaded, so a batch computed against \
             the emptied library's predecessor is refused rather than merged"
        );

        // And the refusal that pairing exists to produce actually happens.
        let err = lib
            .apply(EnrichmentBatch {
                library_generation: Some(before),
                albums: vec![album_genres("1", &["rock"])],
                ..Default::default()
            })
            .expect_err("a batch from before the reset must not be merged");
        assert_eq!(
            err,
            EnrichmentError::Stale {
                current_generation: lib.library_generation()
            }
        );
    }

    /// A reload announces itself over the event bus, naming both of this
    /// reload's tokens, so the metadata daemon can react to it instead of
    /// polling for the same fact.
    ///
    /// The bus is a process-wide singleton, so this filters for the
    /// generation this reload actually produced rather than trusting the
    /// first `LibraryChanged` to arrive — a concurrently running test's
    /// reload would otherwise make this pass or fail for the wrong reason.
    #[test]
    fn a_library_reload_announces_itself_with_both_tokens() {
        use crate::audiocontrol::eventbus::{EventBus, EventSubscription};

        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        let bus = EventBus::instance();
        let (id, receiver) = bus.subscribe(vec![EventSubscription::LibraryChanged]);

        {
            let mut albums = lib.albums.write();
            lib.reset_albums_for_reload(&mut albums);
        }
        let expected_generation = lib.library_generation();

        let event = receiver.try_iter().find(|event| {
            matches!(event, PlayerEvent::LibraryChanged { library_generation, .. }
                if *library_generation == expected_generation)
        });
        bus.unsubscribe(id);

        match event.expect("a library_changed event naming this reload's generation") {
            PlayerEvent::LibraryChanged { library_version, library_generation, .. } => {
                assert_eq!(
                    library_generation, expected_generation,
                    "the event names the generation this reload actually produced"
                );
                assert!(
                    library_version.is_some(),
                    "MPD always has a version token to report, unlike LMS"
                );
            }
            other => panic!("expected LibraryChanged, got {other:?}"),
        }
    }

    /// The announcement a consumer acts on, and the reason there are two.
    ///
    /// The reset's announcement above is made while `library_loaded` is false
    /// and stays false for the whole rebuild, so a consumer that pulled on it
    /// would find `is_loaded: false`, decline to enrich a half-built library and
    /// never be told it had become readable. This one is paired with the flag,
    /// and it names the tokens the load *ends* on rather than the two-bumps-stale
    /// pair the reset emitted — asserted by bumping in between, exactly as
    /// `refresh_library` does before it calls this.
    #[test]
    fn a_finished_load_announces_itself_as_loaded_with_the_tokens_it_ends_on() {
        use crate::audiocontrol::eventbus::{EventBus, EventSubscription};

        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        {
            let mut albums = lib.albums.write();
            lib.reset_albums_for_reload(&mut albums);
        }
        assert!(
            !lib.is_loaded(),
            "a library mid-rebuild reports itself unloaded; that is the state the \
             reset's announcement is made in"
        );
        // `refresh_library`'s closing bump, which happens before it announces.
        let stale = lib.library_version.token();
        lib.library_version.bump();
        let expected = lib.library_version.token();
        assert_ne!(
            stale, expected,
            "the bump has to move the token for this to prove anything"
        );

        let bus = EventBus::instance();
        let (id, receiver) = bus.subscribe(vec![EventSubscription::LibraryChanged]);

        lib.mark_loaded_and_announce();

        // The version carries this library's own nonce, so it identifies the
        // event on a bus every other test publishes to as well.
        let event = receiver.try_iter().find(|event| {
            matches!(event, PlayerEvent::LibraryChanged { library_version, .. }
                if library_version.as_deref() == Some(expected.as_str()))
        });
        bus.unsubscribe(id);

        assert!(
            event.is_some(),
            "a finished load must announce itself naming the version it ends on ({})",
            expected
        );
        assert!(
            lib.is_loaded(),
            "and the library must already report itself loaded, or a consumer that \
             pulls on the event finds nothing to do"
        );
    }

    /// Repeated resets keep moving the generation: a second reload must not
    /// leave a caller holding a token from the first one looking current.
    #[test]
    fn each_reset_moves_the_generation_again() {
        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        let mut seen = vec![lib.library_generation().unwrap()];

        for _ in 0..3 {
            {
                let mut albums = lib.albums.write();
                lib.reset_albums_for_reload(&mut albums);
            }
            let now = lib.library_generation().unwrap();
            assert!(!seen.contains(&now), "{} was already issued", now);
            seen.push(now);
        }
    }

    /// What `refresh_library` does to a batch in flight, without needing an
    /// MPD to reload from: the bump the clear is written against is the whole
    /// of the reload as far as a batch is concerned. A caller holding the
    /// pre-reload generation is refused and told the new one.
    #[test]
    fn a_batch_computed_before_a_reload_is_refused_after_it() {
        let lib = library_with(vec![test_album("1", "Abbey Road", "The Beatles")], vec![]);
        let held = lib.library_generation();

        lib.version().bump_generation();

        let err = lib
            .apply(EnrichmentBatch {
                library_generation: held.clone(),
                albums: vec![album_genres("1", &["rock"])],
                ..Default::default()
            })
            .expect_err("the library this batch describes is gone");
        assert_eq!(
            err,
            EnrichmentError::Stale {
                current_generation: lib.library_generation()
            }
        );
        assert_ne!(lib.library_generation(), held);
    }

    #[test]
    fn a_bump_through_a_handed_out_handle_is_visible_on_the_library() {
        // This is the property the updaters rely on: they hold a clone, and the
        // endpoint reads the library's own handle. It does not exercise delete,
        // which needs a live MPD connection.
        let lib = MPDLibrary::new();
        let before = lib.library_version().unwrap();
        lib.version().bump();
        assert_ne!(lib.library_version().unwrap(), before);
    }

    #[test]
    fn an_mpd_argument_is_quoted_and_escaped() {
        assert_eq!(mpd_quote_argument("a/b.flac").as_deref(), Some(r#""a/b.flac""#));
        assert_eq!(
            mpd_quote_argument(r#"say "hi"\x.flac"#).as_deref(),
            Some(r#""say \"hi\"\\x.flac""#)
        );
    }

    #[test]
    fn an_mpd_argument_with_a_line_break_is_refused() {
        assert_eq!(mpd_quote_argument("x\" 0\nkill"), None);
        assert_eq!(mpd_quote_argument("x\rkill"), None);
    }

    #[test]
    fn a_relative_uri_resolves_below_the_music_directory() {
        assert_eq!(
            path_inside_music_dir("/music", "Artist/Album/01 Song.flac"),
            Some(std::path::PathBuf::from("/music/Artist/Album/01 Song.flac"))
        );
        // A literal percent sign is part of the name, not an escape.
        assert_eq!(
            path_inside_music_dir("/music", "50%20off.flac"),
            Some(std::path::PathBuf::from("/music/50%20off.flac"))
        );
    }

    #[test]
    fn a_uri_that_leaves_the_music_directory_is_refused() {
        for uri in ["/etc/machine-id", "../outside.flac", "a/../../outside.flac", "a/..", "", "a\0b"] {
            assert_eq!(path_inside_music_dir("/music", uri), None, "{uri:?}");
        }
    }

    /// A port nobody listens on.
    fn dead_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    fn library_at(ampd_address: &str) -> MPDLibrary {
        MPDLibrary {
            enhance_metadata: false,
            hostname: "127.0.0.1".into(),
            port: dead_port(),
            ampd_address: ampd_address.into(),
            unsure_pause: Duration::ZERO,
            ..MPDLibrary::new()
        }
    }

    #[test]
    #[serial_test::serial(ampd_scan)]
    fn a_refresh_while_ampd_is_away_does_not_lose_it() {
        let (address, _) = crate::players::mpd::ampd::tests::stand_in();
        let mut library = library_at(&address);
        library.refresh_library().unwrap();
        assert!(library.ampd().is_some());

        library.ampd_address = format!("http://127.0.0.1:{}", dead_port());
        assert!(library.refresh_library().is_err());
        assert!(library.ampd().is_some(), "MPD has no library either");
    }

    /// Right after a boot, with a slow disk, it can take ampd long to answer.
    #[test]
    #[serial_test::serial(ampd_scan)]
    fn ampd_gets_time_to_answer_before_the_library_is_loaded_over_mpd() {
        let (address, asked) = crate::players::mpd::ampd::tests::stand_in_after(3);
        let library = library_at(&address);
        library.refresh_library().unwrap();
        assert!(library.ampd().is_some());
        assert!(asked.lock().len() >= 4);

        // Something that never says what it is must not keep MPD's away.
        let library = library_at(&crate::players::mpd::ampd::tests::stranger("HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n"));
        assert!(library.refresh_library().is_err(), "there is no MPD here");
        assert!(library.ampd().is_none());
    }

    /// The web server keeps these answers until the library changes.
    #[test]
    #[serial_test::serial(ampd_scan)]
    fn genre_lists_that_cannot_be_read_are_errors() {
        let (address, _) = crate::players::mpd::ampd::tests::stand_in();
        let library = library_at(&address);
        library.refresh_library().unwrap();
        assert!(library.get_categories().is_ok());
        assert!(library.get_albums_by_category("Rock").is_ok());
        let away = library.ampd().unwrap().at(&format!("http://127.0.0.1:{}", dead_port()));
        *library.ampd.write() = Some(away);
        assert!(library.get_categories().is_err());
        assert!(library.get_albums_by_category("Rock").is_err());
    }

    #[test]
    #[serial_test::serial(ampd_scan)]
    fn a_change_to_ampd_is_noticed_when_the_connection_is_back() {
        let (address, _) = crate::players::mpd::ampd::tests::stand_in();
        let library = library_at(&address);
        library.albums.write().insert("1".into(), bare_album("From MPD", 1));
        library.server_is_back();
        assert!(library.ampd().is_none(), "nothing is loaded yet, and loading is under way");
        *library.library_loaded.lock() = true;
        library.server_is_back();
        assert!(library.ampd().is_some() && library.albums.read().is_empty());
    }

    #[test]
    #[serial_test::serial(ampd_scan)]
    fn a_list_ampd_cannot_give_is_an_error() {
        let address = crate::players::mpd::ampd::tests::stranger("HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n");
        let (ampd, status, _) = crate::players::mpd::ampd::tests::library();
        let library = library_at(&address);
        library.use_ampd(ampd.at(&address), status);
        assert!(library.list_albums().is_err() && library.list_artists().is_err());
    }

    #[test]
    #[serial_test::serial(ampd_scan)]
    fn a_scan_of_ampd_is_a_background_job_until_it_ends() {
        // Serial with all that find ampd scanning: the list of jobs is global.
        let (ampd, status, asked) = crate::players::mpd::ampd::tests::library();
        let library = library_at("");
        assert!(!library.follow_scan(), "MPD says no more than that it scans");
        library.use_ampd(ampd, status);
        let job = || BackgroundJobs::instance().get_all_jobs().unwrap().into_iter().find(|j| j.id == SCAN_JOB);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while library.following.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let job = job().unwrap();
        assert!(job.finished && job.progress.unwrap().contains("ABBA - Gold - SOS"));
        assert_eq!((job.completed_items, job.total_items), (Some(25), Some(100)));
        assert_eq!(asked.lock().iter().filter(|t| *t == "/library/scan").count(), 3);
    }

    /// Only then may browsers remember it.
    #[test]
    #[serial_test::serial(ampd_scan)]
    fn an_album_certainly_has_no_cover_only_if_ampd_says_so() {
        let (ampd, status, _) = crate::players::mpd::ampd::tests::library();
        let library = library_at("");
        let find = |id: &str| LibraryInterface::find_image(&library, format!("album:{id}"));
        library.albums.write().insert("1".into(), bare_album("From MPD", 1));
        assert!(find("1").is_err(), "MPD is away");
        library.use_ampd(ampd, status);
        assert!(matches!(find("20"), Ok(None)), "it has none");
        assert!(find("21").is_err(), "ampd failed");
        assert!(find("99").is_err(), "no such album");
        assert!(find("x").is_err(), "no such identifier");
    }

    /// With ampd nothing is loaded, and everything still has an answer.
    #[test]
    #[serial_test::serial(ampd_scan)]
    fn with_ampd_the_maps_stay_empty_and_questions_are_passed_on() {
        let (ampd, status, asked) = crate::players::mpd::ampd::tests::library();
        let library = MPDLibrary { enhance_metadata: false, ..MPDLibrary::new() };
        library.albums.write().insert("1".into(), bare_album("Loaded before", 1));
        library.use_ampd(ampd, status);

        assert!(library.albums.read().is_empty() && library.artists.read().is_empty());
        assert!(library.is_loaded());
        assert_eq!(library.counts(), crate::data::library::LibraryCounts { albums: 11, artists: 22, tracks: 33 });
        assert_eq!(library.library_version().as_deref(), Some("v5"));
        assert_eq!(library.library_generation().as_deref(), Some("g1"));

        let albums = library.get_albums();
        assert_eq!((albums.len(), albums[0].tracks_count), (1, Some(2)));
        assert!(albums[0].cover_art.as_deref().is_some_and(|c| c.ends_with("/album:12")));

        // One question for the list, however many artists there are.
        let lists = || asked.lock().iter().filter(|t| t.contains("artist")).count();
        let before = lists();
        let artists = library.list_artists().unwrap();
        assert_eq!((artists.len(), artists[0].1, lists() - before), (1, 3, 1));

        let id = crate::data::Identifier::Numeric(7);
        assert_eq!(library.get_artist_by_id(&id).unwrap().name, "The Beatles");
        assert_eq!(library.get_albums_by_artist_id(&id).len(), 1);
        assert_eq!(library.get_albums_by_artist("the beatles").len(), 1);
        let whole_lists = || asked.lock().iter().filter(|t| *t == "/artists").count();
        let before = whole_lists();
        assert!(library.find_artist_fuzzy("The Beatles").is_some());
        assert_eq!(library.get_artist_by_mbid("m").unwrap().name, "The Beatles");
        assert_eq!(whole_lists(), before);
        assert_eq!(LibraryInterface::album_count_for_artist(&library, &id), 3);
        assert_eq!(library.get_albums_by_genre("Rock").len(), 1);
        assert_eq!(library.get_raw_album_genres(), ["Jazz", "Rock"]);
        assert!(library.get_album_by_artist_and_name("The Beatles", "Abbey Road").is_some());
        assert!(library.get_album_by_track_uri("b/ar/01.flac").is_some());
        assert_eq!(library.apply(EnrichmentBatch::default()).unwrap().library_version.as_deref(), Some("v6"));
    }
}
