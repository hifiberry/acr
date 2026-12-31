use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use parking_lot::{Mutex, RwLock};
use std::time::Instant;
use log::{debug, info, warn, error};
use crate::data::{Album, AlbumArtists, Artist, LibraryError, LibraryInterface, PlayerEvent, PlayerSource};
use crate::data::library::{apply_batch, check_generation, NewArtist};
use acr_types::enrichment::{Applied, EnrichmentBatch, EnrichmentError, EnrichmentSink};
use crate::helpers::http_client;
use crate::players::lms::jsonrps::LmsRpcClient;
use crate::players::lms::lmsaudio::lms_image_url;

/// LMS library interface that provides access to albums and artists
#[derive(Clone)]
pub struct LMSLibrary {
    /// Client for communicating with the LMS server
    client: Arc<LmsRpcClient>,
    
    /// Cache of albums, key is album name
    albums: Arc<RwLock<HashMap<String, Album>>>,
    
    /// Cache of artists, key is artist name
    artists: Arc<RwLock<HashMap<String, Artist>>>,
    
    /// Album to artist relationships
    album_artists: Arc<RwLock<AlbumArtists>>,
    
    /// Flag indicating if library is loaded
    library_loaded: Arc<Mutex<bool>>,
    
    /// Library loading progress (0.0 - 1.0)
    loading_progress: Arc<Mutex<f32>>,
    
    /// Custom artist separators for splitting artist names
    artist_separators: Arc<Mutex<Option<Vec<String>>>>,
    
    /// Flag to control metadata enhancement
    enhance_metadata: bool,
}

impl LMSLibrary {
    /// Create a new LMS library interface with specific connection details
    pub fn with_connection(hostname: &str, port: u16) -> Self {
        debug!("Creating new LMSLibrary with connection {}:{}", hostname, port);
        
        // Create an LmsRpcClient for communicating with the server
        let client = Arc::new(LmsRpcClient::new(hostname, port));
        
        LMSLibrary {
            client,
            albums: Arc::new(RwLock::new(HashMap::new())),
            artists: Arc::new(RwLock::new(HashMap::new())),
            album_artists: Arc::new(RwLock::new(AlbumArtists::new())),
            library_loaded: Arc::new(Mutex::new(false)),
            loading_progress: Arc::new(Mutex::new(0.0)),
            artist_separators: Arc::new(Mutex::new(None)),
            enhance_metadata: true,
        }
    }

    /// Empty the album map for a reload and announce it over the event
    /// stream.
    ///
    /// LMS carries no `LibraryVersion` — see `library_version` and
    /// `library_generation`, both always `None` — so there is no bump to
    /// pair with the clear the way MPD's `reset_albums_for_reload` does. The
    /// event still fires, with both tokens `None`: this backend has nothing
    /// meaningful to put in them and does not need to, because a subscriber
    /// treats the event as a doorbell rather than a value to compare. Before
    /// this event existed, nothing told the metadata daemon a reload had
    /// happened at all; it waited for the next 30-minute poll to notice.
    ///
    /// This announcement says a rebuild has *started*, and `library_loaded` is
    /// false for the whole of it — see [`Self::mark_loaded_and_announce`], which
    /// makes the one a consumer can act on.
    fn reset_albums_for_reload(&self, albums: &mut HashMap<String, Album>) {
        albums.clear();
        self.announce_library_changed();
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

    /// Mark the library loaded and announce the finished load — one step.
    ///
    /// **This is the announcement a consumer of `library_changed` acts on.** The
    /// reset's is made with `library_loaded` false and it stays false until the
    /// rebuild ends, so anything reacting to that event alone would ask
    /// `GET /api/library/lms`, correctly decline to enrich a library reporting
    /// `is_loaded: false`, and never hear that it had become readable. The
    /// metadata daemon's library puller is exactly such a consumer.
    ///
    /// The flag and the event are one call so that moving either alone cannot
    /// silently reopen that gap. MPD pairs the same two for the same reason,
    /// with tokens it actually has.
    fn mark_loaded_and_announce(&self) {
        *self.library_loaded.lock() = true;
        self.announce_library_changed();
    }

    /// The event both announcements send. Identical either way: LMS has no
    /// version machinery, so there is nothing to distinguish them by, and
    /// nothing that needs to be — a doorbell that rings twice is still a
    /// doorbell.
    fn announce_library_changed(&self) {
        crate::audiocontrol::eventbus::EventBus::instance().publish(PlayerEvent::LibraryChanged {
            source: PlayerSource::new("lms".to_string(), "lms".to_string()),
            library_version: None,
            library_generation: None,
        });
    }

    // `request_enrichment` stood here, and it is gone rather than emptied --
    // see MPD's library for the whole reason. In short: the enricher it handed
    // its artist list to was `MetadataClient`, whose `enrich` became a no-op
    // when the nudge route went, and the metadata side builds the same list for
    // itself from `GET /api/library/lms/artists` when the `library_changed`
    // event tells it to look.

    /// Populate calculated fields in album objects
    /// 
    /// This adds derived fields like cover_art URL for albums that don't have them yet
    /// these calculates fields are not stored, but only calculated on demand
    pub fn populate_calculated_album_fields(&self, album: &mut Album) {
        // Add cover_art URL if not present
        if album.cover_art.is_none() {
            if let crate::data::Identifier::Numeric(album_id) = album.id {
                // Use the lms_image_url function from LMS audio controller
                let image_url = format!("{}/album:{}",
                    lms_image_url(), album_id);
                album.cover_art = Some(image_url);
            }
        }
    }

    /// Get the current library loading progress (0.0 to 1.0)
    pub fn get_loading_progress(&self) -> f32 {
        *self.loading_progress.lock()
    }
    
    /// Set custom artist separators for use in library operations
    pub fn set_artist_separators(&mut self, separators: Vec<String>) {
        debug!("Setting custom artist separators in LMSLibrary: {:?}", separators);
        let mut sep_guard = self.artist_separators.lock();
        *sep_guard = Some(separators);
    }
    /// Get custom artist separators for artist name splitting
    pub fn get_artist_separators(&self) -> Option<Vec<String>> {
        // Return the stored separators if available
        self.artist_separators.lock().clone()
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
            let album_artists = album.artists.lock();
            for artist_name in album_artists.iter() {
                artist_names.insert(artist_name.clone());

                // Store album-artist relationship for later
                album_artist_relations.push((album.id.clone(), artist_name.clone()));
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

            // An artist loads unenriched, always -- see MPD's `create_artists`
            // for why the question this used to ask has been dead in every
            // deployed build and was a call across the seam besides. Unlike
            // MPD, an artist here keeps no metadata at all rather than an empty
            // one: that is what this backend has always served.
            artists.insert(artist_name.clone(), artist);
            created_count += 1;
        }
        
        // Update album-artist relationships
        for (album_id, artist_name) in album_artist_relations {
            // Get artist ID (if it exists)
            if let Some(artist) = artists.get(&artist_name) {
                // Add relationship between album and artist
                album_artists.add_mapping(album_id, artist.id.clone());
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
        let mut result = Vec::new();

        // Get albums associated with this artist ID from album_artists mapping
        // The mapping is taken, copied and *released* before the album map.
        // Holding both -- mapping then albums -- is the inversion of the order
        // stated in `data::library`, and with `parking_lot`'s task-fair
        // `RwLock` a queued album-map writer turns it into a permanent
        // three-thread deadlock. The ids are a small set; the copy is cheaper
        // than the hazard.
        let album_ids = self.album_artists.read().get_albums_for_artist(artist_id);

        let albums = self.albums.read();
        for album in albums.values() {
            if album_ids.contains(&album.id) {
                let mut album_clone = album.clone();
                self.populate_calculated_album_fields(&mut album_clone);
                result.push(album_clone);
            }
        }

        result
    }

    /// Get albums by artist name
    pub fn get_albums_by_artist(&self, artist_name: &str) -> Vec<Album> {
        let mut result = Vec::new();

        // First get the artist by name to get the artist ID
        if let Some(artist) = self.get_artist_by_name(artist_name) {
            let artist_id = artist.id;

            // Get albums associated with this artist from album_artists mapping
            // Released before the album map, for the reason given in
            // `get_albums_by_artist_id` above.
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

        result
    }

    /// Get album by artist and album name
    pub fn get_album_by_artist_and_name(&self, artist: &str, album: &str) -> Option<Album> {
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

    /// Get artist by name (case-insensitive)
    pub fn get_artist_by_name(&self, name: &str) -> Option<Artist> {
        let artists = self.artists.read();
        let name_lower = name.to_lowercase();
        artists.get(name)
            .or_else(|| {
                artists.iter()
                    .find(|(k, _)| k.to_lowercase() == name_lower)
                    .map(|(_, v)| v)
            })
            .cloned()
    }    /// Returns the URL for a track's cover artwork
    /// 
    /// # Arguments
    /// * `track_id` - The ID of the track, which can be extracted from track URI
    /// 
    /// # Returns
    /// A string containing the URL for the track's cover artwork in the format:
    /// `http://<server>:<port>/music/<track_id>/cover.jpg`
    pub fn track_cover_url(&self, track_id: &str) -> String {
        // Get server address from the client
        let server_addr = match self.client.get_server_address() {
            Ok(addr) => addr,
            Err(_) => "localhost".to_string(), // Default to localhost if we can't get the address
        };
        
        // Get server port from the client
        let port = self.client.get_server_port();
        
        // Extract the track ID from the URI if it's in a format like file:///path/to/track
        let id = if track_id.contains("://") {
            // For file URIs, extract just the file path part
            if let Some(path) = track_id.split("://").nth(1) {
                path
            } else {
                track_id
            }
        } else {
            track_id
        };
        
        // Construct and return the URL
        format!("http://{}:{}/music/{}/cover.jpg", server_addr, port, id)
    }
}

impl LibraryInterface for LMSLibrary {
    fn new() -> Self {
        debug!("Creating new LMSLibrary with default connection");
        Self::with_connection("localhost", 9000) // Default LMS port is 9000
    }
    fn is_loaded(&self) -> bool {
        let loaded = self.library_loaded.lock();
        debug!("Library is_loaded check returning: {}", *loaded);
        *loaded
    }
    
    fn refresh_library(&self) -> Result<(), LibraryError> {
        debug!("Refreshing LMS library data using LMSLibraryLoader");
        let start_time = Instant::now();
        
        // Use our LMSLibraryLoader to load albums
        let loader = super::libraryloader::LMSLibraryLoader::new(
            self.client.clone()
        );
        
        // Get artist separators from the configuration, if any
        let artist_separators = self.get_artist_separators();
        
        let result = match loader.load_albums_from_lms(artist_separators) {
            Ok(albums) => {
                // Mark as not loaded during update
                { let mut loaded = self.library_loaded.lock(); *loaded = false; }

                // Reset loading progress to 0
                { let mut progress = self.loading_progress.lock(); *progress = 0.0; }
                
                // Update albums collection
                {
                    let mut self_albums = self.albums.write();
                    self.reset_albums_for_reload(&mut self_albums);

                    self.insert_loaded_albums(&mut self_albums, albums);

                    info!("Updated library with {} albums", self_albums.len());
                }
                
                // Create artists and update album-artist relationships
                if let Err(e) = self.create_artists() {
                    error!("Error creating artists: {}", e);
                }
                // Mark as loaded, announce it, and update progress. The flag and
                // the event are one call - see `mark_loaded_and_announce`.
                info!("Setting library_loaded flag to true");
                self.mark_loaded_and_announce();

                { let mut progress = self.loading_progress.lock(); *progress = 1.0; }
                
                let total_time = start_time.elapsed();
                info!("Library load complete in {:.2?}", total_time);
                
                Ok(())
            },
            Err(e) => {
                error!("Error loading LMS library: {}", e);
                Err(e)
            }
        };
        
        result
    }
    
    fn counts(&self) -> crate::data::library::LibraryCounts {
        // Counted under the read locks, without copying a single album.
        let albums = self.albums.read();
        crate::data::library::LibraryCounts {
            albums: albums.len(),
            artists: self.artists.read().len(),
            tracks: albums.values().map(|album| album.tracks.lock().len()).sum(),
        }
    }

    fn get_albums(&self) -> Vec<Album> {
        warn!("Retrieving all albums from LMSLibrary");
        let albums = self.albums.read();
        info!("LMSLibrary contains {} albums", albums.len());
        albums.values().cloned().map(|mut album| {
            self.populate_calculated_album_fields(&mut album);
            album
        }).collect()
    }
    fn get_artists(&self) -> Vec<Artist> {
        let artists = self.artists.read();
        info!("LMSLibrary returning {} artists from get_artists", artists.len());
        artists.values().cloned().collect()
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
    
    fn get_albums_by_artist_id(&self, artist_id: &crate::data::Identifier) -> Vec<Album> {
        self.get_albums_by_artist_id(artist_id)
    }
    fn get_image(&self, identifier: String) -> Option<(Vec<u8>, String)> {
        debug!("Retrieving image for identifier: {}", identifier);
        
        // Check if the identifier starts with "album:"
        if let Some(album_id_str) = identifier.strip_prefix("album:") {
            debug!("Detected album identifier: {}", album_id_str);
            
            // Parse the album ID as a numeric ID
            match album_id_str.parse::<u64>() {
                Ok(album_id_num) => {
                    let album_id = crate::data::Identifier::Numeric(album_id_num);
                    warn!("Parsed album ID: {}", album_id);
                    let album = self.get_album_by_id(&album_id);
                    
                    // Get the first track from the album (if any) with proper lifetime handling
                    let track = album.and_then(|a| {
                        let tracks_guard = a.tracks.lock();
                        tracks_guard.first().cloned()
                    });

                    // Extract the track ID if available, otherwise fall back to URI
                    let track_id = track.and_then(|t| {
                        // First try the id field
                        t.id.map(|id| match id {
                            crate::data::Identifier::String(s) => s,
                            crate::data::Identifier::Numeric(n) => n.to_string(),
                        })
                        // Fall back to URI if no ID is available
                        .or_else(|| t.uri.clone())
                    })
                    .unwrap_or_else(|| "0".to_string());
                    let track_cover_url = self.track_cover_url(&track_id);
                    warn!("Track cover URL: {}", track_cover_url);
                    // Fetch the image data from the URL using  http client
                    match http_client::new_http_client(2).get_binary(&track_cover_url) {
                        Ok((data, content_type)) => {
                            debug!("Successfully retrieved image data");
                            return Some((data, content_type));
                        },
                        Err(e) => {
                            warn!("Failed to retrieve image data: {}", e);
                            return None;
                        }
                    }
                    
                },
                Err(e) => {
                    warn!("Failed to parse album ID '{}' as a number: {}", album_id_str, e);
                    return None;
                }
            }
        }
        
        // If we reach here, the identifier is not supported
        warn!("Unsupported image identifier format: {}", identifier);
        None
    }

    fn force_update(&self) -> bool {
        // Send a rescan command to the LMS server
        match self.client.control_request("0:0:0:0:0:0:0:0", "rescan", vec![]) {
            Ok(_) => {
                debug!("Successfully sent rescan command to LMS server");
                true
            },
            Err(e) => {
                error!("Failed to send rescan command to LMS server: {}", e);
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
            "library_loaded".to_string(),
            "loading_progress".to_string(),
            "enhance_metadata".to_string(),
            "server_address".to_string(),
            "server_port".to_string(),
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
                    "name": "LMSLibrary",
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
                Some(self.albums.read().len().to_string())
            },
            "artist_count" => {
                Some(self.artists.read().len().to_string())
            },
            "track_count" => {
                let mut total_tracks = 0;
                let albums = self.albums.read();
                for album in albums.values() {
                    let tracks = album.tracks.lock();
                    total_tracks += tracks.len();
                }
                Some(total_tracks.to_string())
            },
            "server_address" => {
                if let Ok(address) = self.client.get_server_address() {
                    Some(address)
                } else {
                    Some("unknown".to_string())
                }
            },
            "server_port" => Some(self.client.get_server_port().to_string()),
            "library_loaded" => {
                Some(self.library_loaded.lock().to_string())
            },
            "loading_progress" => {
                Some(format!("{:.2}", *self.loading_progress.lock()))
            },
            "enhance_metadata" => Some(self.enhance_metadata.to_string()),
            _ => None,
        }
    }
    
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// LMS accepts enrichment results even though it tracks neither a version
    /// nor a generation. `library_generation()` stays absent, which is what
    /// tells a caller to name none.
    fn as_enrichment_sink(&self) -> Option<&dyn EnrichmentSink> {
        Some(self)
    }
}
impl EnrichmentSink for LMSLibrary {
    /// Merge one batch of enrichment results into the loaded library.
    ///
    /// The merge is `data::library::apply_batch`, the same body MPD uses. What
    /// differs is only what LMS does not have: no counters, so nothing to bump,
    /// no generation for a batch to be stale against, and no validator on its
    /// lists for a bump to invalidate. A batch that names a generation is still
    /// refused, because this library cannot honour the claim it makes - it
    /// cannot tell whether it has reloaded since. A caller reads that off
    /// `library_generation()` being absent and names none.
    fn apply(&self, batch: EnrichmentBatch) -> Result<Applied, EnrichmentError> {
        check_generation(&batch, self.library_generation())?;

        // `WithoutMetadata`: unlike MPD, an artist this library knows nothing
        // about carries no metadata at all -- see `create_artists` -- so an
        // artist a split creates must not carry one either.
        let (applied, _changed) = apply_batch(
            &self.albums,
            &self.artists,
            &self.album_artists,
            NewArtist::WithoutMetadata,
            &batch,
        );
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acr_types::enrichment::ArtistSummary;
    use crate::data::Identifier;

    fn empty_library() -> LMSLibrary {
        LMSLibrary::with_connection("localhost", 9000)
    }

    fn test_album(id: u64, name: &str, artist: &str) -> Album {
        Album {
            id: Identifier::Numeric(id),
            name: name.to_string(),
            artists: Arc::new(parking_lot::Mutex::new(vec![artist.to_string()])),
            artists_flat: None,
            release_date: None,
            tracks: Arc::new(parking_lot::Mutex::new(Vec::new())),
            tracks_count: None,
            cover_art: None,
            uri: None,
            genres: Vec::new(),
        }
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
                    test_album(1, "Greatest Hits", "Queen"),
                    test_album(2, "Greatest Hits", "ABBA"),
                    test_album(3, "Arrival", "ABBA"),
                ],
            );
        }

        assert_eq!(lib.albums.read().len(), 3, "no album may replace another");

        let queen = lib.get_album_by_artist_and_name("queen", "Greatest Hits").expect("Queen's album");
        assert_eq!(queen.id, Identifier::Numeric(1));
        let abba = lib.get_album_by_artist_and_name("ABBA", "Greatest Hits").expect("ABBA's album");
        assert_eq!(abba.id, Identifier::Numeric(2));
        assert!(lib.get_album_by_artist_and_name("Queen", "Arrival").is_none());

        for id in 1..=3 {
            let id = Identifier::Numeric(id);
            assert_eq!(lib.get_album_by_id(&id).expect("album by id").id, id);
        }
        assert!(lib.get_album_by_id(&Identifier::Numeric(4)).is_none());
    }

    fn test_artist(name: &str) -> Artist {
        Artist {
            id: Identifier::String(name.to_string()),
            name: name.to_string(),
            is_multi: false,
            metadata: None,
        }
    }

    /// LMS has no version or generation to report, but a reload still rings
    /// the doorbell: without this event, nothing told the metadata daemon a
    /// reload had happened until the 30-minute backstop poll caught it. Both
    /// tokens go out `None` rather than the event being skipped.
    ///
    /// The bus is a process-wide singleton, so this filters for events from
    /// this test's own source rather than trusting the first `LibraryChanged`
    /// to arrive.
    #[test]
    fn a_reload_announces_itself_even_with_no_version_machinery() {
        use crate::audiocontrol::eventbus::{EventBus, EventSubscription};

        let lib = empty_library();
        let bus = EventBus::instance();
        let (id, receiver) = bus.subscribe(vec![EventSubscription::LibraryChanged]);

        {
            let mut albums = lib.albums.write();
            lib.reset_albums_for_reload(&mut albums);
        }

        let event = receiver.try_iter().find(|event| {
            matches!(event, PlayerEvent::LibraryChanged { source, .. } if source.player_name() == "lms")
        });
        bus.unsubscribe(id);

        match event.expect("a library_changed event from the lms source") {
            PlayerEvent::LibraryChanged { library_version, library_generation, .. } => {
                assert_eq!(library_version, None, "LMS has no version to report");
                assert_eq!(library_generation, None, "LMS has no generation to report");
            }
            other => panic!("expected LibraryChanged, got {other:?}"),
        }
    }

    /// The announcement a consumer acts on, and why there are two.
    ///
    /// The reset's is made while `library_loaded` is false — asserted here,
    /// because that is the whole reason the second one exists: a consumer that
    /// pulled on the reset's event alone would find `is_loaded: false`, correctly
    /// decline to enrich a library mid-rebuild, and never hear that it had
    /// finished. The flag and the announcement are one call, so this asserts
    /// both moved together.
    #[test]
    fn a_finished_load_marks_the_library_loaded_and_announces_it() {
        use crate::audiocontrol::eventbus::{EventBus, EventSubscription};

        let lib = empty_library();
        {
            let mut albums = lib.albums.write();
            lib.reset_albums_for_reload(&mut albums);
        }
        assert!(
            !lib.is_loaded(),
            "the reset's announcement is made with the library unloaded"
        );

        let bus = EventBus::instance();
        let (id, receiver) = bus.subscribe(vec![EventSubscription::LibraryChanged]);

        lib.mark_loaded_and_announce();

        let event = receiver.try_iter().find(|event| {
            matches!(event, PlayerEvent::LibraryChanged { source, .. } if source.player_name() == "lms")
        });
        bus.unsubscribe(id);

        assert!(
            event.is_some(),
            "a finished load must announce itself over the event bus"
        );
        assert!(
            lib.is_loaded(),
            "and must have marked the library loaded first, or the consumer that \
             reacts to the event finds nothing to do"
        );
    }

    /// The same merge MPD gets, reached through this backend's own sink.
    #[test]
    fn an_artist_summary_replaces_mbid_multi_and_genres() {
        let lib = empty_library();
        lib.artists
            .write()
            .insert("Simon & Garfunkel".into(), test_artist("Simon & Garfunkel"));

        let applied = lib
            .apply(EnrichmentBatch {
                library_generation: None,
                artists: vec![ArtistSummary {
                    name: "Simon & Garfunkel".into(),
                    mbid: vec!["a".into(), "b".into()],
                    is_multi: true,
                    genres: vec!["folk".into()],
                    thumb_url: vec![],
                    split_into: None,
                    ..Default::default()
                }],
                albums: vec![],
            })
            .unwrap();

        assert_eq!(applied.artists, 1);
        assert_eq!(
            applied.library_version, None,
            "LMS has no version to hand back"
        );
        let artists = lib.artists.read();
        let a = &artists["Simon & Garfunkel"];
        assert!(a.is_multi);
        assert_eq!(a.metadata.as_ref().unwrap().mbid, vec!["a", "b"]);
        assert_eq!(a.metadata.as_ref().unwrap().genres, vec!["folk"]);
    }

    /// LMS reports no generation, so a batch that names one was computed
    /// against something this library is not.
    #[test]
    fn a_batch_that_names_a_generation_is_refused() {
        let lib = empty_library();
        let err = lib
            .apply(EnrichmentBatch {
                library_generation: Some("whatever".into()),
                ..Default::default()
            })
            .unwrap_err();

        assert_eq!(
            err,
            EnrichmentError::Stale {
                current_generation: None
            }
        );
        assert_eq!(
            lib.library_generation(),
            None,
            "and the absent generation is what tells a caller to name none"
        );
    }

    // A test that `request_enrichment` asked about artists and no albums stood
    // here, and went with the method. It asserted a property LMS no longer
    // has: the metadata side discovers work for itself now, and its puller
    // offers every player's albums that carry no genres. See
    // doc/communications.md, which records that as a live gap rather than
    // leaving a test to imply otherwise.
}
