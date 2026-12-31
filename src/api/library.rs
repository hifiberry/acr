use crate::AudioController;
use crate::data::{Album, Artist, Identifier};
use crate::data::library::ArtistMatchType;
use rocket::serde::json::Json;
use rocket::{delete, get, post, State};
use std::sync::Arc;
use rocket::response::status::Custom;
use rocket::http::Status;
use serde::Serialize;
use chrono::Datelike;

fn match_type_str(mt: &ArtistMatchType) -> String {
    match mt {
        ArtistMatchType::Exact => "exact".to_string(),
        ArtistMatchType::CaseInsensitive => "case_insensitive".to_string(),
        ArtistMatchType::Fuzzy => "fuzzy".to_string(),
    }
}

/// Response structure for library information
#[derive(serde::Serialize)]
pub struct LibraryResponse {
    player_name: String,
    player_id: String,
    has_library: bool,
    is_loaded: bool,
    albums_count: usize,
    artists_count: usize,
    tracks_count: usize,
    supports_delete: bool,
    /// Increases whenever the library's contents change. Absent for a backend
    /// that does not track changes - the same signal as a missing ETag.
    #[serde(skip_serializing_if = "Option::is_none")]
    library_version: Option<String>,
    /// Changes when the library is *reloaded*, and not when its contents
    /// change. This is what a caller names in an enrichment batch and what a
    /// 409 from `POST /library/<p>/enrichment` compares; `library_version`
    /// above is the ETag validator and the seen-token, and the two are not
    /// interchangeable.
    ///
    /// Unlike `library_version` it carries no prefix component: it is not a
    /// validator for anything a proxy rewrites, and a prefixed one would never
    /// match the token the library actually holds. Absent for a backend that
    /// cannot track reloads, which tells a caller to name no generation.
    #[serde(skip_serializing_if = "Option::is_none")]
    library_generation: Option<String>,
}

/// Response structure for library list - lists all players with library info
#[derive(serde::Serialize)]
pub struct LibraryListResponse {
    players: Vec<LibraryPlayerInfo>,
}

/// Response structure for library metadata
#[derive(serde::Serialize)]
pub struct MetadataResponse {
    player_name: String,
    metadata: std::collections::HashMap<String, serde_json::Value>,
}

/// Response structure for a single metadata key-value pair
#[derive(serde::Serialize)]
pub struct MetadataKeyResponse {
    player_name: String,
    key: String,
    value: Option<serde_json::Value>,
}

/// Player information with library status
#[derive(serde::Serialize)]
pub struct LibraryPlayerInfo {
    player_name: String,
    player_id: String,
    has_library: bool,
    is_loaded: bool,
    supports_delete: bool,
}

/// Response structure for albums list
#[derive(serde::Serialize)]
pub struct AlbumsResponse {
    player_name: String,
    count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    albums: Vec<Album>,
}

/// Response structure for albums list using the DTO model
#[derive(serde::Serialize)]
pub struct AlbumsDTOResponse {
    player_name: String,
    count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    albums: Vec<AlbumDTO>,
}

/// Enhanced artist information with album count
#[derive(Serialize)]
struct EnhancedArtist<'a> {
    /// Reference to the original artist
    #[serde(flatten)]
    artist: &'a Artist,
    /// Number of albums associated with this artist
    albums_count: usize,
}

/// Response structure for artists list
#[derive(serde::Serialize)]
pub struct ArtistsResponse<'a> {
    player_name: String,
    count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artists: Vec<EnhancedArtist<'a>>,
}

/// Response structure for a single artist
#[derive(serde::Serialize)]
pub struct ArtistResponse {
    player_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    artist: Option<Artist>,
    /// Only present when a fuzzy search was requested
    #[serde(skip_serializing_if = "Option::is_none")]
    match_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    match_score: Option<f64>,
    /// Actual name in the library (may differ from query when fuzzy/CI match)
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<String>,
}

impl ArtistResponse {
    /// Build a single-artist response, rewriting the artist's image paths for
    /// the client's prefix on the way in.
    ///
    /// The rewrite lives here rather than at each call site for the same
    /// reason `create_album_dto` takes a prefix: a struct literal preceded by
    /// a separate rewrite is forgettable, and forgetting it is silent - the
    /// un-prefixed path falls through nginx to the SPA, which answers 200 with
    /// index.html. Built this way, a further artist endpoint cannot compile
    /// without supplying a prefix.
    fn new(
        player_name: String,
        artist: Option<Artist>,
        forwarded_prefix: Option<&str>,
    ) -> Self {
        let artist = artist.map(|mut a| {
            crate::api::urlprefix::rewrite_artist_thumb_urls(&mut a, forwarded_prefix);
            a
        });

        Self {
            player_name,
            artist,
            match_type: None,
            match_score: None,
            matched_name: None,
            query: None,
        }
    }

    /// Attach the fuzzy-search fields to a response built by `new`.
    fn with_match(
        mut self,
        match_type: Option<String>,
        match_score: Option<f64>,
        matched_name: Option<String>,
        query: Option<String>,
    ) -> Self {
        self.match_type = match_type;
        self.match_score = match_score;
        self.matched_name = matched_name;
        self.query = query;
        self
    }
}

/// Response structure for a single album (always includes tracks)
#[derive(serde::Serialize)]
pub struct AlbumResponse {
    player_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<Album>,
}

/// Response structure for a single album using the DTO model
#[derive(serde::Serialize)]
pub struct AlbumDTOResponse {
    player_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<AlbumDTO>,
}

/// Response structure for albums by artist (without tracks)
#[derive(serde::Serialize)]
pub struct ArtistAlbumsResponse {
    player_name: String,
    artist_name: String,
    count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    albums: Vec<Album>,
}

/// Response structure for albums by artist using the DTO model
#[derive(serde::Serialize)]
pub struct ArtistAlbumsDTOResponse {
    player_name: String,
    artist_name: String,
    count: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    albums: Vec<AlbumDTO>,
    /// Only present when a fuzzy search was requested
    #[serde(skip_serializing_if = "Option::is_none")]
    match_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    match_score: Option<f64>,
    /// Actual name in the library (may differ from query when fuzzy/CI match)
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<String>,
}

/// Custom response structure for artist data with specific field order
#[derive(serde::Serialize)]
struct ArtistCustomResponse {
    name: String,
    id: String,
    is_multi: bool,
    album_count: usize,
    thumb_url: Vec<String>,
}

impl ArtistCustomResponse {
    /// Build a list entry, rewriting its thumbnails for the client's prefix.
    ///
    /// The prefix is a required argument for the same reason it is on
    /// `create_album_dto`: omitting it is silent, and only wrong for proxied
    /// clients.
    fn new(
        name: String,
        id: String,
        is_multi: bool,
        album_count: usize,
        mut thumb_url: Vec<String>,
        forwarded_prefix: Option<&str>,
    ) -> Self {
        crate::api::urlprefix::rewrite_thumb_urls(&mut thumb_url, forwarded_prefix);
        Self {
            name,
            id,
            is_multi,
            album_count,
            thumb_url,
        }
    }
}

/// Data Transfer Object for Album to include tracks_count without modifying Album struct
#[derive(serde::Serialize)]
struct AlbumDTO {
    id: String,
    name: String,
    artists: Vec<String>,
    release_date: Option<chrono::NaiveDate>,
    tracks_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    tracks: Option<Vec<crate::data::track::Track>>,
    cover_art: Option<String>,
    uri: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    genres: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    categories: Vec<String>,
    /// The album-artist string as the backend reported it, before it was split.
    ///
    /// `artists` above is the result of splitting this on separators, and the
    /// split is lossy: "Emerson" plus "Lake" plus "Palmer" cannot be turned back
    /// into the name they came from. The metadata daemon needs that name to ask
    /// MusicBrainz whether the split was right at all, so it is served here.
    /// Additive, and absent for a library that recorded none.
    #[serde(skip_serializing_if = "Option::is_none")]
    album_artist: Option<String>,
}

fn albums_response(player_name: &str, albums: Vec<Album>, forwarded_prefix: Option<&str>) -> AlbumsDTOResponse {
    let albums: Vec<AlbumDTO> =
        albums.into_iter().map(|album| create_album_dto(album, false, forwarded_prefix)).collect();
    AlbumsDTOResponse { player_name: player_name.to_string(), count: albums.len(), albums }
}

/// The token of a list with categories: they also depend on the genre
/// configuration, which can change while the library stays as it is.
fn with_categories(version: Option<String>) -> Option<String> {
    let tag = crate::helpers::genre_cleanup::genre_config_tag();
    version.map(|v| if tag.is_empty() { v } else { format!("{v}-{tag}") })
}

/// Creates an AlbumDTO from an Album with optional track inclusion.
///
/// `forwarded_prefix` is required rather than optional-by-omission: a handler
/// that forgot it would emit paths a proxied client cannot fetch, and the
/// failure is silent - the un-prefixed path falls through nginx to the SPA,
/// which answers 200 with index.html.
///
/// This is the only way to build an `AlbumDTO`. The conversion used to live in
/// a `From<Album>` impl with the rewrite layered on top here, which left an
/// un-rewritten DTO obtainable without a prefix in hand - exactly the mistake
/// this signature exists to make impossible.
fn create_album_dto(
    album: Album,
    include_tracks: bool,
    forwarded_prefix: Option<&str>,
) -> AlbumDTO {
    // Get the tracks for counting and optional inclusion
    let tracks_lock = album.tracks.lock();

    let tracks_count = album.tracks_count.unwrap_or(tracks_lock.len());
    let tracks = if include_tracks {
        Some(tracks_lock.clone())
    } else {
        None
    };

    // Get artists
    let artists = album.artists.lock().clone();

    // Drop the lock before returning
    drop(tracks_lock);

    // Compute categories: only genres with explicit mappings configured
    let categories = crate::helpers::genre_cleanup::map_to_categories_global(album.genres.clone());

    AlbumDTO {
        id: album.id.to_string(),
        name: album.name,
        artists,
        release_date: album.release_date,
        tracks_count,
        tracks,
        cover_art: album
            .cover_art
            .map(|url| crate::api::urlprefix::rewrite_api_relative_url(&url, forwarded_prefix)),
        uri: album.uri,
        genres: album.genres,
        categories,
        album_artist: album.artists_flat,
    }
}

/// List all players with library information
#[get("/library")]
pub fn list_libraries(controller: &State<Arc<AudioController>>) -> Json<LibraryListResponse> {
    let controllers = controller.inner().list_controllers();
    let mut players = Vec::new();
    
    // Iterate through all controllers and check their library status
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        let player_name = ctrl.get_player_name();
        let player_id = ctrl.get_player_id();
        let library = ctrl.get_library();

        // Determine library status
        let (has_library, is_loaded, supports_delete) = match &library {
            Some(lib) => (true, lib.is_loaded(), lib.supports_delete()),
            None => (false, false, false),
        };

        // Add player info to the list
        players.push(LibraryPlayerInfo {
            player_name,
            player_id,
            has_library,
            is_loaded,
            supports_delete,
        });
    }
    
    Json(LibraryListResponse { players })
}

/// Get library information for a player
#[get("/library/<player_name>")]
pub fn get_library_info(
    player_name: &str,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>,
) -> Result<Json<LibraryResponse>, Custom<Json<LibraryResponse>>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Read the version before the data - see the comment in
                // get_player_albums below for why the order matters. It is
                // benign for this handler today, since it emits no ETag,
                // but this is the endpoint a client is meant to poll instead
                // of revalidating each list, which makes it the most likely
                // place to grow one next - so keep the ordering right now.
                //
                // The token folds in the client's prefix, exactly as the list
                // ETags do. If it did not, a client whose route changed would
                // poll this, see no change, and never re-fetch lists whose
                // paths are now wrong for it.
                let library_version = crate::api::urlprefix::prefixed_library_version(
                    library.library_version(),
                    forwarded_prefix.as_deref(),
                );

                // Get basic library info
                let is_loaded = library.is_loaded();
                let supports_delete = library.supports_delete();
                let counts = library.counts();

                return Ok(Json(LibraryResponse {
                    player_name: player_name.to_string(),
                    player_id: ctrl.get_player_id(),
                    has_library: true,
                    is_loaded,
                    albums_count: counts.albums,
                    artists_count: counts.artists,
                    tracks_count: counts.tracks,
                    supports_delete,
                    library_version,
                    library_generation: library.library_generation(),
                }));
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    Json(LibraryResponse {
                        player_name: player_name.to_string(),
                        player_id: ctrl.get_player_id(),
                        has_library: false,
                        is_loaded: false,
                        albums_count: 0,
                        artists_count: 0,
                        tracks_count: 0,
                        supports_delete: false,
                        library_version: None,
                        library_generation: None,
                    }),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        Json(LibraryResponse {
            player_name: player_name.to_string(),
            player_id: "unknown".to_string(),
            has_library: false,
            is_loaded: false,
            albums_count: 0,
            artists_count: 0,
            tracks_count: 0,
            supports_delete: false,
            library_version: None,
            library_generation: None,
        }),
    ))
}

/// Get all albums for a player
/// 
/// This endpoint returns albums without track data but includes track count
#[get("/library/<player_name>/albums")]
pub fn get_player_albums(
    player_name: &str,
    lists: crate::api::listcache::Lists<'_>,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<crate::api::validated::Validated<AlbumsDTOResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();

    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Read the version before the data. The background sweep
                // writes to the library and only then bumps the version, on
                // its own thread, under a lock this read does not share. If
                // we read the data first, a sweep landing in between would
                // let a client walk away with pre-update data labelled with
                // the post-update token - a false 304 on every request until
                // the next bump, serving stale data the whole time. Reading
                // the version first can only make the token stale relative
                // to the data, which costs one extra revalidation - never a
                // false hit.
                //
                // The client's prefix is part of the token: the paths in this
                // body are built for it, so two clients on different routes
                // hold different representations of this one URL, and a
                // validator naming only the library's contents would let one
                // of them get a 304 for the other's body.
                let prefix = forwarded_prefix.as_deref();
                let version = crate::api::urlprefix::prefixed_library_version(library.library_version(), prefix);

                // If the client's token already matches, or the list was built
                // before at this version, no data is touched. Skipping straight
                // past `list_albums()` and the DTO build is the whole point -
                // on the test library that build costs ~0.37s on a Pi.
                return lists.answer("albums", &[player_name, prefix.unwrap_or("")], with_categories(version), || {
                    let albums = library.list_albums().map_err(unreadable)?;
                    Ok(albums_response(player_name, albums, prefix))
                });
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Get all artists for a player
#[get("/library/<player_name>/artists")]
pub fn get_player_artists(
    player_name: &str,
    lists: crate::api::listcache::Lists<'_>,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<crate::api::validated::Validated<serde_json::Value>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Read the version before the data - see the comment in
                // get_player_albums above for why the order matters: reading
                // it after the data risks labelling a pre-update list with a
                // post-update token, which is a false 304 (a stale list that
                // never revalidates until the next bump). Reading it first
                // only risks the opposite - one wasted revalidation.
                //
                // The client's prefix is part of the token - see the same
                // call in get_player_albums for why a validator built from
                // library state alone would serve one client's body to
                // another on a different route.
                let prefix = forwarded_prefix.as_deref();
                let version = crate::api::urlprefix::prefixed_library_version(library.library_version(), prefix);

                // As in get_player_albums: no data is touched for a list that
                // the client or the cache has at this version.
                return lists.answer("artists", &[player_name, prefix.unwrap_or("")], version, || {
                    // Get all artists
                    let mut artists = library.list_artists().map_err(unreadable)?;

                    // Sort artists by name
                    artists.sort_by_cached_key(|(artist, _)| artist.name.to_lowercase());

                    // Create a custom JSON response with only the required fields
                    let mut artists_json = Vec::with_capacity(artists.len());

                    for (artist, album_count) in &artists {
                        // Extract all thumbnail URLs from metadata if available
                        let thumb_urls = artist.metadata.as_ref()
                            .map(|meta| meta.thumb_url.clone())
                            .unwrap_or_default();

                        // Create a struct with fields in the specific order
                        let artist_data = ArtistCustomResponse::new(
                            artist.name.clone(),
                            artist.id.to_string(),
                            artist.is_multi,
                            *album_count,
                            thumb_urls,
                            prefix,
                        );

                        // Convert to serde_json::Value to include in the response
                        if let Ok(json_value) = serde_json::to_value(artist_data) {
                            artists_json.push(json_value);
                        }
                    }

                    // Build the final response
                    Ok(serde_json::json!({
                        "player_name": player_name,
                        "count": artists.len(),
                        "artists": artists_json
                    }))
                });
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Get a specific album by ID
/// 
/// This endpoint always includes track data for the album
#[get("/library/<player_name>/album/by-id/<album_id>")]
pub fn get_album_by_id(
    player_name: &str,
    album_id: &str,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<Json<AlbumDTOResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Create identifier based on album_id format
                let identifier = if let Ok(id) = album_id.parse::<u64>() {
                    crate::data::Identifier::Numeric(id)
                } else {
                    crate::data::Identifier::String(album_id.to_string())
                };
                
                // Get the album by ID
                let album_option = library.get_album_by_id(&identifier);
                
                // Convert album to DTO with tracks included
                let album_dto = album_option.map(|album| create_album_dto(album, true, forwarded_prefix.as_deref()));
                
                return Ok(Json(AlbumDTOResponse {
                    player_name: player_name.to_string(),
                    album: album_dto,
                }));
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Get all albums by a specific artist
///
/// Pass `?fuzzy=true` to enable fuzzy/flexible artist name matching.
/// The response will then include `match_type`, `match_score`, `matched_name`
/// and `query` fields to indicate how the artist was found.
/// This endpoint returns albums without track data but includes track count.
#[get("/library/<player_name>/albums/by-artist/<artist_name>?<fuzzy>")]
pub fn get_albums_by_artist(
    player_name: &str,
    artist_name: &str,
    fuzzy: Option<bool>,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<Json<ArtistAlbumsDTOResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();

    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                // Resolve artist – either via fuzzy or exact lookup
                let (artist, mt, ms, mn) = if fuzzy.unwrap_or(false) {
                    match library.find_artist_fuzzy(artist_name) {
                        Some(m) => {
                            let mt = match_type_str(&m.match_type);
                            let mn = m.artist.name.clone();
                            (Some(m.artist), Some(mt), Some(m.score), Some(mn))
                        }
                        None => (None, None, None, None),
                    }
                } else {
                    (library.get_artist_by_name(artist_name), None, None, None)
                };

                return match artist {
                    Some(a) => {
                        let albums = library.get_albums_by_artist_id(&a.id);
                        let album_dtos: Vec<AlbumDTO> = albums.into_iter()
                            .map(|album| create_album_dto(album, false, forwarded_prefix.as_deref()))
                            .collect();
                        Ok(Json(ArtistAlbumsDTOResponse {
                            player_name: player_name.to_string(),
                            artist_name: mn.clone().unwrap_or_else(|| artist_name.to_string()),
                            count: album_dtos.len(),
                            albums: album_dtos,
                            match_type: mt,
                            match_score: ms,
                            matched_name: mn,
                            query: fuzzy.unwrap_or(false).then(|| artist_name.to_string()),
                        }))
                    }
                    None => Err(Custom(
                        Status::NotFound,
                        format!("Artist '{}' not found", artist_name),
                    )),
                };
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Get all albums by a specific artist ID
/// 
/// This endpoint returns albums without track data but includes track count
#[get("/library/<player_name>/albums/by-artist-id/<artist_id>")]
pub fn get_albums_by_artist_id(
    player_name: &str,
    artist_id: &str,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<Json<ArtistAlbumsDTOResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Parse the artist ID
                let artist_id_parsed = match artist_id.parse::<u64>() {
                    Ok(id) => id,
                    Err(_) => {
                        return Err(Custom(
                            Status::BadRequest,
                            format!("Invalid artist ID: {}", artist_id),
                        ));
                    }
                };
                
                // Create Identifier and get albums by artist ID
                let artist_id_identifier = crate::data::Identifier::Numeric(artist_id_parsed);
                let albums = library.get_albums_by_artist_id(&artist_id_identifier);
                
                // Convert albums to DTOs without including tracks
                let album_dtos = albums.into_iter()
                    .map(|album| create_album_dto(album, false, forwarded_prefix.as_deref()))
                    .collect::<Vec<AlbumDTO>>();

                // Try to find the artist name for better response
                let artist_name = library.get_artist_by_id(&artist_id_identifier)
                    .map_or_else(
                        || format!("Artist ID: {}", artist_id),
                        |artist| artist.name
                    );
                
                return Ok(Json(ArtistAlbumsDTOResponse {
                    player_name: player_name.to_string(),
                    artist_name,
                    count: album_dtos.len(),
                    albums: album_dtos,
                    match_type: None,
                    match_score: None,
                    matched_name: None,
                    query: None,
                }));
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Response structure for genres list
#[derive(serde::Serialize)]
pub struct GenresResponse {
    player_name: String,
    count: usize,
    genres: Vec<String>,
}

/// Response structure for categories list
#[derive(serde::Serialize)]
pub struct CategoriesResponse {
    player_name: String,
    count: usize,
    categories: Vec<String>,
}

/// Get all genres available in the library (union of album tags and artist metadata)
///
/// Pass `?raw=true` to skip genre cleanup and return the raw tags from files/metadata.
#[get("/library/<player_name>/genres?<raw>")]
pub fn get_library_genres(
    player_name: &str,
    raw: Option<bool>,
    controller: &State<Arc<AudioController>>
) -> Result<Json<GenresResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                let genres = if raw.unwrap_or(false) {
                    library.get_raw_genres()
                } else {
                    library.get_genres()
                };
                let count = genres.len();
                return Ok(Json(GenresResponse {
                    player_name: player_name.to_string(),
                    count,
                    genres,
                }));
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }
    Err(Custom(Status::NotFound, format!("Player '{}' not found", player_name)))
}

/// Get all albums filtered by genre (case-insensitive)
#[get("/library/<player_name>/albums/by-genre/<genre>")]
pub fn get_albums_by_genre(
    player_name: &str,
    genre: &str,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<Json<AlbumsDTOResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                let albums = library.get_albums_by_genre(genre);
                let album_dtos: Vec<AlbumDTO> = albums.into_iter()
                    .map(|album| create_album_dto(album, false, forwarded_prefix.as_deref()))
                    .collect();
                return Ok(Json(AlbumsDTOResponse {
                    player_name: player_name.to_string(),
                    count: album_dtos.len(),
                    albums: album_dtos,
                }));
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }
    Err(Custom(Status::NotFound, format!("Player '{}' not found", player_name)))
}

/// Get all categories (mapped/cleaned genre labels) available in the library
#[get("/library/<player_name>/categories")]
pub fn get_library_categories(
    player_name: &str,
    lists: crate::api::listcache::Lists<'_>,
    controller: &State<Arc<AudioController>>
) -> Result<crate::api::validated::Validated<CategoriesResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                // The version first, as in get_player_albums.
                let version = with_categories(library.library_version());
                return lists.answer("categories", &[player_name], version, || {
                    let categories = library.get_categories().map_err(unreadable)?;
                    Ok(CategoriesResponse {
                        player_name: player_name.to_string(),
                        count: categories.len(),
                        categories,
                    })
                });
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }
    Err(Custom(Status::NotFound, format!("Player '{}' not found", player_name)))
}

/// Get all albums filtered by category (case-insensitive, cleanup applied)
#[get("/library/<player_name>/albums/by-category/<category>")]
pub fn get_albums_by_category(
    player_name: &str,
    category: &str,
    lists: crate::api::listcache::Lists<'_>,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<crate::api::validated::Validated<AlbumsDTOResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                // The version first, as in get_player_albums.
                let prefix = forwarded_prefix.as_deref();
                let version = crate::api::urlprefix::prefixed_library_version(library.library_version(), prefix);
                let key = [player_name, category, prefix.unwrap_or("")];
                return lists.answer("category", &key, with_categories(version), || {
                    let albums = library.get_albums_by_category(category).map_err(unreadable)?;
                    Ok(albums_response(player_name, albums, prefix))
                });
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }
    Err(Custom(Status::NotFound, format!("Player '{}' not found", player_name)))
}

/// The library exists but cannot be read now.
fn unreadable(e: crate::data::library::LibraryError) -> Custom<String> {
    Custom(Status::ServiceUnavailable, format!("The library cannot be read: {}", e))
}

/// How many of the albums each artist takes part in.
fn album_counts(albums: &[Album]) -> std::collections::HashMap<String, usize> {
    let mut counts = std::collections::HashMap::new();
    for album in albums {
        let names: std::collections::HashSet<String> = album.artists.lock().iter().cloned().collect();
        for name in names {
            *counts.entry(name).or_insert(0) += 1;
        }
    }
    counts
}

/// Get all artists filtered by category via artist metadata (case-insensitive, cleanup applied)
#[get("/library/<player_name>/artists/by-category/<category>")]
pub fn get_artists_by_category(
    player_name: &str,
    category: &str,
    controller: &State<Arc<AudioController>>
) -> Result<Json<serde_json::Value>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                let artists = library.get_artists_by_category(category);
                let album_counts = album_counts(&library.get_albums());
                let enhanced: Vec<serde_json::Value> = artists.iter().map(|artist| {
                    let albums_count = album_counts.get(&artist.name).copied().unwrap_or(0);
                    serde_json::json!({
                        "id": artist.id.to_string(),
                        "name": artist.name,
                        "is_multi": artist.is_multi,
                        "albums_count": albums_count,
                    })
                }).collect();
                return Ok(Json(serde_json::json!({
                    "player_name": player_name,
                    "category": category,
                    "count": enhanced.len(),
                    "artists": enhanced,
                })));
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }
    Err(Custom(Status::NotFound, format!("Player '{}' not found", player_name)))
}

/// Get all artists filtered by genre via artist metadata (case-insensitive)
#[get("/library/<player_name>/artists/by-genre/<genre>")]
pub fn get_artists_by_genre(
    player_name: &str,
    genre: &str,
    controller: &State<Arc<AudioController>>
) -> Result<Json<serde_json::Value>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                let artists = library.get_artists_by_genre(genre);
                let album_counts = album_counts(&library.get_albums());
                let enhanced: Vec<serde_json::Value> = artists.iter().map(|artist| {
                    let albums_count = album_counts.get(&artist.name).copied().unwrap_or(0);
                    serde_json::json!({
                        "id": artist.id.to_string(),
                        "name": artist.name,
                        "is_multi": artist.is_multi,
                        "albums_count": albums_count,
                    })
                }).collect();
                return Ok(Json(serde_json::json!({
                    "player_name": player_name,
                    "genre": genre,
                    "count": enhanced.len(),
                    "artists": enhanced,
                })));
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }
    Err(Custom(Status::NotFound, format!("Player '{}' not found", player_name)))
}

/// Refresh the library for a player
#[get("/library/<player_name>/refresh")]
pub fn refresh_player_library(
    player_name: &str,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>,
) -> Result<Json<LibraryResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Trigger library refresh
                match library.refresh_library() {
                    Ok(_) => {
                        // Read the version before the data - see the comment
                        // in get_player_albums for why the order matters. The
                        // token folds in the client's prefix, as every other
                        // emission of it does; a client comparing this against
                        // one from a different route must see them differ.
                        let library_version = crate::api::urlprefix::prefixed_library_version(
                            library.library_version(),
                            forwarded_prefix.as_deref(),
                        );

                        // Get updated library info
                        let is_loaded = library.is_loaded();
                        let counts = library.counts();

                        return Ok(Json(LibraryResponse {
                            player_name: player_name.to_string(),
                            player_id: ctrl.get_player_id(),
                            has_library: true,
                            is_loaded,
                            albums_count: counts.albums,
                            artists_count: counts.artists,
                            tracks_count: counts.tracks,
                            supports_delete: library.supports_delete(),
                            library_version,
                            // Read after the refresh, so a caller that
                            // triggered one is told the generation it produced
                            // rather than the one it replaced.
                            library_generation: library.library_generation(),
                        }));
                    },
                    Err(e) => {
                        return Err(Custom(
                            Status::InternalServerError,
                            format!("Failed to refresh library: {}", e),
                        ));
                    }
                }
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Force an update of the underlying library in the player system
/// 
/// This endpoint tells the player to scan for new or changed files, which
/// may trigger a media database update in the backend system.
#[post("/library/<player_name>/update")]
pub fn update_player_library(
    player_name: &str, 
    controller: &State<Arc<AudioController>>
) -> Result<Json<serde_json::Value>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Force an update of the library
                let success = library.force_update();
                
                // Return the result
                return Ok(Json(serde_json::json!({
                    "player_name": player_name,
                    "update_started": success
                })));
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Get a specific artist by name.
///
/// Pass `?fuzzy=true` to enable fuzzy/flexible matching.
/// When a fuzzy match is found, the response includes `match_type`,
/// `match_score`, `matched_name` (actual library name), and `query`.
#[get("/library/<player_name>/artist/by-name/<artist_name>?<fuzzy>")]
pub fn get_artist_by_name(
    player_name: &str,
    artist_name: &str,
    fuzzy: Option<bool>,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<Json<ArtistResponse>, Custom<String>> {
    if !fuzzy.unwrap_or(false) {
        return get_artist_internal(player_name, artist_name, controller, ArtistLookupType::ByName, forwarded_prefix.as_deref());
    }

    // Flexible path
    let controllers = controller.inner().list_controllers();
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                let (artist, mt, ms, mn) = match library.find_artist_fuzzy(artist_name) {
                    Some(m) => {
                        let mt = match_type_str(&m.match_type);
                        let mn = m.artist.name.clone();
                        (Some(m.artist), Some(mt), Some(m.score), Some(mn))
                    }
                    None => (None, None, None, None),
                };
                return Ok(Json(
                    ArtistResponse::new(
                        player_name.to_string(),
                        artist,
                        forwarded_prefix.as_deref(),
                    )
                    .with_match(mt, ms, mn, Some(artist_name.to_string())),
                ));
            } else {
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Get a specific artist by ID
#[get("/library/<player_name>/artist/by-id/<artist_id>")]
pub fn get_artist_by_id(
    player_name: &str,
    artist_id: &str,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<Json<ArtistResponse>, Custom<String>> {
    get_artist_internal(player_name, artist_id, controller, ArtistLookupType::ById, forwarded_prefix.as_deref())
}

/// Get a specific artist by MusicBrainz ID (MBID)
#[get("/library/<player_name>/artist/by-mbid/<mbid>")]
pub fn get_artist_by_mbid(
    player_name: &str,
    mbid: &str,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<Json<ArtistResponse>, Custom<String>> {
    get_artist_internal(player_name, mbid, controller, ArtistLookupType::ByMbid, forwarded_prefix.as_deref())
}

/// Enum representing the different ways to look up an artist
enum ArtistLookupType {
    ByName,
    ById,
    ByMbid,
}

/// Internal function to handle artist lookup by name, ID, or MBID
/// 
/// This function abstracts the common logic for all artist endpoints
fn get_artist_internal(
    player_name: &str,
    identifier: &str,
    controller: &State<Arc<AudioController>>,
    lookup_type: ArtistLookupType,
    forwarded_prefix: Option<&str>,
) -> Result<Json<ArtistResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Get the artist based on the lookup type
                let artist = match lookup_type {
                    ArtistLookupType::ByName => {
                        // Get artist by name
                        library.get_artist_by_name(identifier)
                    },
                    ArtistLookupType::ById => {
                        // Try to parse the ID as u64
                        match identifier.parse::<u64>() {
                            Ok(id) => {
                                // Find artist with matching ID
                                library.get_artist_by_id(&crate::data::Identifier::Numeric(id))
                            },
                            Err(_) => {
                                return Err(Custom(
                                    Status::BadRequest,
                                    format!("Invalid artist ID format: {}", identifier),
                                ));
                            }
                        }
                    },
                    ArtistLookupType::ByMbid => {
                        library.get_artist_by_mbid(identifier)
                    }
                };
                
                // The library holds the whole answer, and nothing is fetched
                // here.
                //
                // It used to hold only what its *lists* are built from, and
                // this route merged the biography, its source and the banner
                // over the top by calling `GET /artist/<b64>` on the metadata
                // daemon — one request per artist-detail request, and one of
                // the last two live calls this daemon made across the seam. No
                // route on the metadata daemon may be called by this one, so
                // the merge moved to where a batch already lands:
                // `ArtistSummary` carries those three fields alongside the
                // thumbnails and `data::library`'s enrichment merge writes all
                // of them.
                //
                // What a client sees keeps its shape and arrives later. Before,
                // an artist whose sweep had not yet reported could still answer
                // with a biography, because this route read the metadata side's
                // own cache directly. Now it answers without one until the
                // batch arrives — the same eventual consistency the genres and
                // thumbnails in this very response have always had, and bounded
                // by the same sweep.
                //
                // `is_partial_match` did not survive the old merge either, and
                // nothing here regresses by leaving it out. Both of its writers
                // — the artist updater and the artist store — set it inside
                // `if let Some(meta) = &mut artist.metadata` after
                // `clear_metadata()` has already set that same metadata to
                // `None` on the same path, so it can only ever be `false` or
                // absent today.

                return Ok(Json(ArtistResponse::new(
                    player_name.to_string(),
                    artist,
                    forwarded_prefix,
                )));
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
     ))
}

/// Interpreting the `size` query parameter, and the 400 body that names the
/// sizes that would have worked, live with the resize ladder they wrap: both
/// daemons serve resized images, and the cover art routes moved out of this
/// package.
pub use acr_images::imageresize::{parse_size, size_error_body};

/// Produce a downscaled version of a library image through the image cache.
///
/// Returns `None` when the identifier does not correspond to a cached album cover,
/// in which case the caller serves the original. Resizing is a best-effort
/// improvement, never a reason to fail a request that would otherwise succeed.
fn resize_via_cache(
    library: &dyn crate::data::library::LibraryInterface,
    identifier: &str,
    rung: u32,
) -> Option<(Vec<u8>, String)> {
    let album_id_str = identifier.strip_prefix("album:")?;
    let album_id = crate::data::Identifier::Numeric(album_id_str.parse().ok()?);
    let album = library.get_album_by_id(&album_id)?;

    let artist = {
        let artists = album.artists.lock();
        artists.first().cloned().unwrap_or_else(|| "Unknown Artist".to_string())
    };
    let year = album.release_date.map(|d| d.year());
    let base = crate::helpers::local_coverart::album_cache_key(&artist, &album.name, year);

    match crate::helpers::imagecache::get_or_create_variant(format!("{}/cover", base), rung) {
        Ok(result) => Some(result),
        Err(e) => {
            log::debug!("No variant for {} at {}px: {}", identifier, rung, e);
            None
        }
    }
}

/// What `get_image` answers with: the bytes, or somewhere else to get them.
///
/// Only artist art takes the second arm. See [`artist_image_location`].
///
/// The redirect carries a cache header of its own. The image it points at is
/// already cached for a day, but without this the *redirect* is re-fetched on
/// every request forever -- an extra round trip per artist image, permanently,
/// for a destination that is a pure function of the name and the size and so
/// cannot go stale for any reason the client could detect.
#[derive(rocket::response::Responder)]
pub enum ImageOrRedirect {
    Image(crate::api::imageresponse::ImageReply),
    Elsewhere(CacheableRedirect),
    Missing(MissingCover),
}

/// A 404 a client may remember for a while.
///
/// Finding out that an album has no cover takes a look into its folder and its
/// files, on a disk that may be slow, and a grid asks for all of its albums on
/// every visit. Not for long, because a cover may be added, and never when the
/// library could not find out: that may work again a moment later.
#[derive(rocket::response::Responder)]
#[response(status = 404)]
pub struct MissingCover {
    message: String,
    cache_control: rocket::http::Header<'static>,
}

impl MissingCover {
    fn of(identifier: &str) -> Self {
        Self {
            message: format!("Image with identifier '{}' not found", identifier),
            cache_control: rocket::http::Header::new("Cache-Control", "public, max-age=300"),
        }
    }
}

/// A redirect a client may remember for as long as it remembers the image.
#[derive(rocket::response::Responder)]
pub struct CacheableRedirect {
    inner: rocket::response::Redirect,
    cache_control: rocket::http::Header<'static>,
}

impl CacheableRedirect {
    fn to(location: String) -> Self {
        Self {
            inner: rocket::response::Redirect::found(location),
            cache_control: rocket::http::Header::new(
                "Cache-Control",
                crate::api::imageresponse::REVALIDATE_DAILY_CACHE,
            ),
        }
    }
}

/// The artist name in an image identifier, or `None` when it names something
/// else.
///
/// A base64url identifier is decoded first, exactly as the libraries' own
/// `get_image` does, so `artist:` reaches this whether it was sent plainly or
/// encoded. An identifier that decodes to something else is not consumed here:
/// the caller passes the *original* string on, and the library decodes it
/// again for itself.
///
/// An empty name is **not** an artist. `artist:` with nothing after it would
/// otherwise build a redirect to `/api/coverart/artist//image`, whose empty
/// segment Rocket collapses -- landing the request on the artist *search*
/// route, which answers `200 application/json` on a path a client asked for an
/// image on. Returning `None` here lets it fall through to the 404 it has
/// always had. A 302 to the wrong route is worse than the 404 it replaces.
fn artist_in_identifier(identifier: &str) -> Option<String> {
    let named = |name: &str| (!name.is_empty()).then(|| name.to_string());
    if let Some(name) = identifier.strip_prefix("artist:") {
        return named(name);
    }
    if crate::helpers::url_encoding::is_url_safe_base64(identifier) {
        let decoded = crate::helpers::url_encoding::decode_url_safe(identifier)?;
        return decoded.strip_prefix("artist:").and_then(named);
    }
    None
}

/// Where an artist's image actually lives, as a path this daemon can send a
/// client to.
///
/// It is the metadata side's own route, and the same path the artist lists
/// have always put in `thumb_url` — see `populate_calculated_artist_fields` in
/// the MPD library, which builds this very string when an artist has no
/// thumbnail of its own. `size` travels with it, because that route resizes
/// artist art and this one never could: `resize_via_cache` answers only for
/// `album:` identifiers, so a `size` asked for here has always been ignored.
fn artist_image_location(
    artist_name: &str,
    size: Option<&str>,
    forwarded_prefix: Option<&str>,
) -> String {
    let path = format!(
        "{}/coverart/artist/{}/image",
        crate::constants::API_PREFIX,
        crate::helpers::url_encoding::encode_url_safe(artist_name)
    );
    let mut location = crate::api::urlprefix::rewrite_api_relative_url(&path, forwarded_prefix);
    if let Some(size) = size {
        location.push_str("?size=");
        location.push_str(&urlencoding::encode(size));
    }
    location
}

/// Retrieve an image from the library based on an identifier
///
/// This endpoint maps directly to the library's get_image function, allowing
/// access to image data like album covers and artist images through the REST API.
/// The identifier format depends on the library implementation, but typically
/// supports formats like "album:123" for album covers and "artist:Artist Name" for artist images.
///
/// An optional `size` query parameter requests a downscaled variant, rounded up
/// to the next rung of 100/200/400/800 pixels on the longest edge. Omitting it,
/// or requesting a size above the top rung or the original's own size, serves the
/// original bytes unchanged.
///
/// **An `artist:` identifier answers 302 rather than bytes.** Artist art is the
/// metadata side's: it is fetched from providers, stored in the artist store
/// and downloaded on first use, and none of that is in this daemon. Serving it
/// here meant `GET /coverart/artist/<b64>/image` against the metadata daemon,
/// which the one-way seam forbids, so this names that route instead of calling
/// it. The redirect target is the path the artist lists already hand clients,
/// it resizes where this route silently would not, and every HTTP client that
/// follows redirects — which is every browser, `URLSession`, `requests` and
/// `curl -L` — sees the same image. A client that follows no redirects sees a
/// 302 where it saw bytes.
#[get("/library/<player_name>/image/<identifier>?<size>")]
pub fn get_image(
    player_name: &str,
    identifier: &str,
    size: Option<&str>,
    if_none_match: crate::api::imageresponse::IfNoneMatch<'_>,
    forwarded_prefix: crate::api::urlprefix::ForwardedPrefix,
    controller: &State<Arc<AudioController>>
) -> Result<ImageOrRedirect, Custom<String>> {
    use crate::api::imageresponse::{reply, IMMUTABLE_CACHE, REVALIDATE_DAILY_CACHE};

    let target = parse_size(size)
        .map_err(|e| Custom(Status::BadRequest, size_error_body(&e)))?;

    // Only `album:` identifiers are immutable under their id. `artist:` art can be
    // replaced by the user (see `src/api/coverart.rs`), and bare track URLs are not
    // addressed by a stable id either, so both must revalidate rather than being
    // cached for a year with no server-side remedy.
    let cache_control = if identifier.starts_with("album:") {
        IMMUTABLE_CACHE
    } else {
        REVALIDATE_DAILY_CACHE
    };

    let controllers = controller.inner().list_controllers();

    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Artist art is not this daemon's to serve; name where it is.
                // Placed inside the player loop rather than before it so that
                // an unknown player and a player with no library still answer
                // 404, as they always have, rather than being redirected to an
                // image whose absence would be reported by a different route.
                if let Some(artist_name) = artist_in_identifier(identifier) {
                    return Ok(ImageOrRedirect::Elsewhere(CacheableRedirect::to(
                        artist_image_location(
                            &artist_name,
                            size,
                            forwarded_prefix.as_deref(),
                        ),
                    )));
                }

                // Try the variant first when one was asked for. The original is only
                // fetched if that finds nothing, because fetching it unconditionally
                // costs a ~243KB read per thumbnail on MPD and a full HTTP round trip
                // to the server on LMS -- paid on every request, and thrown away
                // whenever a variant is served.
                //
                // This cannot turn a 404 into a 200: `resize_via_cache` only answers
                // for an `album:` identifier whose album resolves and whose cover is
                // in the image cache, and every library that populates that cache
                // consults it first in `get_image` too. With no `size`, `target` is
                // `None`, nothing here runs, and the original bytes are returned
                // exactly as before -- the compatibility guarantee this whole feature
                // rests on.
                let resized = target
                    .and_then(|rung| resize_via_cache(library.as_ref(), identifier, rung));

                let mut none_for_sure = false;
                let image = match resized {
                    Some(variant) => Some(variant),
                    // The library keeps what it finds in the image cache, so
                    // there may be a variant now. Browsers keep an album cover
                    // for a year: were the original sent this first time, every
                    // browser would keep the original of each album.
                    None => {
                        let found = library.find_image(identifier.to_string());
                        none_for_sure = matches!(found, Ok(None));
                        found.ok().flatten().map(|original| {
                            target
                                .and_then(|rung| resize_via_cache(library.as_ref(), identifier, rung))
                                .unwrap_or(original)
                        })
                    }
                };

                if let Some((data, mime_type)) = image {
                    return Ok(ImageOrRedirect::Image(reply(
                        data,
                        &mime_type,
                        cache_control,
                        if_none_match.0,
                    )));
                } else if none_for_sure {
                    return Ok(ImageOrRedirect::Missing(MissingCover::of(identifier)));
                } else {
                    // Image not found
                    return Err(Custom(
                        Status::NotFound,
                        format!("Image with identifier '{}' not found", identifier),
                    ));
                }
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
      ))
}

/// Get all metadata for a player's library
#[get("/library/<player_name>/meta")]
pub fn get_library_metadata(
    player_name: &str,
    controller: &State<Arc<AudioController>>
) -> Result<Json<MetadataResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Get all metadata as a HashMap
                let metadata = library.get_metadata()
                    .unwrap_or_default();
                
                return Ok(Json(MetadataResponse {
                    player_name: player_name.to_string(),
                    metadata,
                }));
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Get a specific metadata key for a player's library
#[get("/library/<player_name>/meta/<key>")]
pub fn get_library_metadata_key(
    player_name: &str,
    key: &str,
    controller: &State<Arc<AudioController>>
) -> Result<Json<MetadataKeyResponse>, Custom<String>> {
    let controllers = controller.inner().list_controllers();
    
    // Find the controller with the matching name
    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            // Check if the player has a library
            if let Some(library) = ctrl.get_library() {
                // Get all metadata
                let metadata = library.get_metadata()
                    .unwrap_or_default();
                
                // Get the specific key
                let value = metadata.get(key).cloned();
                
                return Ok(Json(MetadataKeyResponse {
                    player_name: player_name.to_string(),
                    key: key.to_string(),
                    value,
                }));
            } else {
                // Player exists but doesn't have a library
                return Err(Custom(
                    Status::NotFound,
                    format!("Player '{}' does not have a library", player_name),
                ));
            }
        }
    }

    // Player not found
    Err(Custom(
        Status::NotFound,
        format!("Player '{}' not found", player_name),
    ))
}

/// Response structure for delete operations
#[derive(serde::Serialize)]
pub struct DeleteResponse {
    success: bool,
    message: String,
}

/// Delete an album and all its tracks from the library filesystem
#[delete("/library/<player_name>/album/<album_id>")]
pub fn delete_library_album(
    player_name: &str,
    album_id: &str,
    controller: &State<Arc<AudioController>>,
) -> Custom<Json<DeleteResponse>> {
    let controllers = controller.inner().list_controllers();

    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                if !library.supports_delete() {
                    return Custom(
                        Status::MethodNotAllowed,
                        Json(DeleteResponse {
                            success: false,
                            message: format!("Player '{}' does not support deletion", player_name),
                        }),
                    );
                }
                let id = if let Ok(num) = album_id.parse::<u64>() {
                    Identifier::Numeric(num)
                } else {
                    Identifier::String(album_id.to_string())
                };
                match library.delete_album(&id) {
                    Ok(()) => return Custom(
                        Status::Ok,
                        Json(DeleteResponse {
                            success: true,
                            message: format!("Album '{}' deleted", album_id),
                        }),
                    ),
                    Err(e) => return Custom(
                        Status::InternalServerError,
                        Json(DeleteResponse {
                            success: false,
                            message: format!("Failed to delete album: {}", e),
                        }),
                    ),
                }
            } else {
                return Custom(
                    Status::NotFound,
                    Json(DeleteResponse {
                        success: false,
                        message: format!("Player '{}' does not have a library", player_name),
                    }),
                );
            }
        }
    }

    Custom(
        Status::NotFound,
        Json(DeleteResponse {
            success: false,
            message: format!("Player '{}' not found", player_name),
        }),
    )
}

/// Delete a single track from the library filesystem by its URI
///
/// The track_uri path segment is percent-encoded (standard URL encoding).
#[delete("/library/<player_name>/track/<track_uri>")]
pub fn delete_library_track(
    player_name: &str,
    track_uri: &str,
    controller: &State<Arc<AudioController>>,
) -> Custom<Json<DeleteResponse>> {
    let controllers = controller.inner().list_controllers();

    // Rocket has already percent-decoded the segment; decoding again would
    // turn a file literally named `50%20off.flac` into `50 off.flac`.
    let decoded_uri = track_uri.to_string();

    for ctrl_lock in controllers {
        let ctrl = ctrl_lock.read();
        if ctrl.get_player_name() == player_name {
            if let Some(library) = ctrl.get_library() {
                if !library.supports_delete() {
                    return Custom(
                        Status::MethodNotAllowed,
                        Json(DeleteResponse {
                            success: false,
                            message: format!("Player '{}' does not support deletion", player_name),
                        }),
                    );
                }
                match library.delete_track(&decoded_uri) {
                    Ok(()) => return Custom(
                        Status::Ok,
                        Json(DeleteResponse {
                            success: true,
                            message: format!("Track '{}' deleted", decoded_uri),
                        }),
                    ),
                    Err(e) => return Custom(
                        Status::InternalServerError,
                        Json(DeleteResponse {
                            success: false,
                            message: format!("Failed to delete track: {}", e),
                        }),
                    ),
                }
            } else {
                return Custom(
                    Status::NotFound,
                    Json(DeleteResponse {
                        success: false,
                        message: format!("Player '{}' does not have a library", player_name),
                    }),
                );
            }
        }
    }

    Custom(
        Status::NotFound,
        Json(DeleteResponse {
            success: false,
            message: format!("Player '{}' not found", player_name),
        }),
    )
}

#[cfg(test)]
mod tests {

    /// `artist:` with no name must not be redirected.
    ///
    /// It would build `/api/coverart/artist//image`, whose empty segment Rocket
    /// collapses -- landing on the artist *search* route, which answers 200
    /// with JSON on a path the client asked for an image on. The route answered
    /// 404 before this redirect existed and must still.
    #[test]
    fn an_artist_identifier_with_no_name_is_not_an_artist() {
        assert_eq!(super::artist_in_identifier("artist:Pink Floyd").as_deref(), Some("Pink Floyd"));
        assert_eq!(super::artist_in_identifier("artist:"), None);

        // And through the base64url form, which is how a client usually sends it.
        let encoded = crate::helpers::url_encoding::encode_url_safe("artist:");
        assert_eq!(super::artist_in_identifier(&encoded), None);
        let encoded = crate::helpers::url_encoding::encode_url_safe("artist:Pink Floyd");
        assert_eq!(super::artist_in_identifier(&encoded).as_deref(), Some("Pink Floyd"));
    }

    use super::*;
    use serial_test::serial;
    // `Album`, `Artist`, `Identifier` and `Arc` all arrive via `super::*`
    // from the file's existing imports; only `Mutex` is new here.
    use parking_lot::Mutex;

    // Both `resize_via_cache` tests below only need to reach the identifier
    // and album-id parsing at the top of the function, so they never actually
    // touch the cache — but they still point the global image cache at a
    // `TempDir` (the seam `ImageCache::initialize` provides) rather than the
    // real `/var/lib/audiocontrol/cache/images`, and are `#[serial]` because
    // that cache is process-global, same as imagecache.rs's own tests.
    #[test]
    #[serial]
    fn resize_via_cache_ignores_non_album_identifiers() {
        use crate::data::library::LibraryInterface;
        use crate::helpers::imagecache::ImageCache;
        use crate::players::mpd::library::MPDLibrary;

        let temp_dir = tempfile::TempDir::new().unwrap();
        ImageCache::initialize(temp_dir.path()).unwrap();

        let library = MPDLibrary::new();
        assert_eq!(resize_via_cache(&library, "artist:Foo", 400), None);
    }

    #[test]
    #[serial]
    fn resize_via_cache_ignores_unparseable_album_ids() {
        use crate::data::library::LibraryInterface;
        use crate::helpers::imagecache::ImageCache;
        use crate::players::mpd::library::MPDLibrary;

        let temp_dir = tempfile::TempDir::new().unwrap();
        ImageCache::initialize(temp_dir.path()).unwrap();

        let library = MPDLibrary::new();
        assert_eq!(resize_via_cache(&library, "album:not-a-number", 400), None);
    }

    fn album_with_cover(cover_art: Option<&str>) -> Album {
        Album {
            id: Identifier::Numeric(7),
            name: "Test Album".to_string(),
            artists: Arc::new(Mutex::new(vec!["Test Artist".to_string()])),
            artists_flat: None,
            release_date: None,
            tracks: Arc::new(Mutex::new(Vec::new())),
            tracks_count: None,
            cover_art: cover_art.map(ToOwned::to_owned),
            uri: None,
            genres: Vec::new(),
        }
    }

    /// The metadata daemon reads this field to learn the name it may make a
    /// split claim about. It is the only place the unsplit album-artist string
    /// is served, and it is omitted rather than empty where the library
    /// recorded none, so an older library is not read as having reported "".
    #[test]
    fn an_album_dto_serves_the_recorded_album_artist_only_when_there_is_one() {
        let mut split = album_with_cover(None);
        split.artists = Arc::new(Mutex::new(vec![
            "Emerson".to_string(),
            "Lake".to_string(),
            "Palmer".to_string(),
        ]));
        split.artists_flat = Some("Emerson, Lake & Palmer".to_string());

        let dto = create_album_dto(split, false, None);
        assert_eq!(dto.album_artist.as_deref(), Some("Emerson, Lake & Palmer"));
        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["album_artist"], "Emerson, Lake & Palmer");

        let bare = create_album_dto(album_with_cover(None), false, None);
        assert_eq!(bare.album_artist, None);
        assert!(
            serde_json::to_value(&bare).unwrap().get("album_artist").is_none(),
            "absent, not null: nothing was recorded"
        );
    }

    #[test]
    fn an_album_dto_gains_the_prefix_on_its_cover_art() {
        let dto = create_album_dto(
            album_with_cover(Some("/api/library/mpd/image/album:7")),
            false,
            Some("/api/audiocontrol"),
        );
        assert_eq!(
            dto.cover_art.as_deref(),
            Some("/api/audiocontrol/library/mpd/image/album:7")
        );
    }

    #[test]
    fn an_album_dto_without_a_prefix_is_unchanged() {
        let dto = create_album_dto(
            album_with_cover(Some("/api/library/mpd/image/album:7")),
            false,
            None,
        );
        assert_eq!(dto.cover_art.as_deref(), Some("/api/library/mpd/image/album:7"));
    }

    #[test]
    fn an_album_without_cover_art_is_handled() {
        let dto = create_album_dto(album_with_cover(None), false, Some("/api/audiocontrol"));
        assert!(dto.cover_art.is_none());
    }

    #[test]
    fn an_already_prefixed_cover_is_not_doubled() {
        let dto = create_album_dto(
            album_with_cover(Some("/api/audiocontrol/library/mpd/image/album:7")),
            false,
            Some("/api/audiocontrol"),
        );
        assert_eq!(
            dto.cover_art.as_deref(),
            Some("/api/audiocontrol/library/mpd/image/album:7")
        );
    }

    use crate::data::metadata::ArtistMeta;

    fn artist_with_thumbs(thumbs: Vec<&str>) -> Artist {
        let mut meta = ArtistMeta::new();
        meta.thumb_url = thumbs.into_iter().map(ToOwned::to_owned).collect();
        Artist {
            id: Identifier::Numeric(3),
            name: "Test Artist".to_string(),
            is_multi: false,
            metadata: Some(meta),
        }
    }

    #[test]
    fn an_artist_list_entry_gains_the_prefix() {
        let entry = ArtistCustomResponse::new(
            "Test Artist".to_string(),
            "3".to_string(),
            false,
            2,
            vec!["/api/coverart/artist/YWJj/image".to_string()],
            Some("/api/audiocontrol"),
        );
        assert_eq!(entry.thumb_url[0], "/api/audiocontrol/coverart/artist/YWJj/image");
    }

    // ---------------------------------------------------------------------
    // Route-level tests.
    //
    // The unit tests above prove the builders rewrite what they are given.
    // They say nothing about whether a handler passes the request's prefix to
    // them at all, and a handler that dropped it would keep compiling and keep
    // passing every one of them. These dispatch a real request through Rocket
    // and read the prefix out of the JSON the client would actually receive.
    // ---------------------------------------------------------------------

    use crate::data::library::{LibraryError, LibraryInterface};
    use crate::data::{LoopMode, PlaybackState, PlayerCapabilitySet, PlayerCommand, Song, Track};
    use crate::players::PlayerController;
    use rocket::http::Header;
    use rocket::local::blocking::Client;

    /// A library holding exactly one album and one artist, both with internal
    /// image paths, and a fixed version token.
    struct StubLibrary;

    impl StubLibrary {
        fn album() -> Album {
            Album {
                id: Identifier::Numeric(7),
                name: "Stub Album".to_string(),
                artists: Arc::new(Mutex::new(vec!["Stub Artist".to_string()])),
                artists_flat: None,
                release_date: None,
                tracks: Arc::new(Mutex::new(Vec::new())),
                tracks_count: None,
                cover_art: Some("/api/library/stub/image/album:7".to_string()),
                uri: None,
                genres: Vec::new(),
            }
        }

        fn artist() -> Artist {
            let mut artist = artist_with_thumbs(vec![
                "/api/coverart/artist/YWJj/image",
                "https://example.com/artist.png",
            ]);
            // The detail fields, held by the library because an enrichment
            // batch delivered them. Nothing fetches these per request any more.
            let meta = artist.metadata.as_mut().expect("the fixture has metadata");
            meta.biography = Some("A stub biography.".to_string());
            meta.biography_source = Some("TheAudioDB".to_string());
            meta.banner_url = vec!["https://example.com/banner.png".to_string()];
            artist
        }
    }

    impl LibraryInterface for StubLibrary {
        fn new() -> Self {
            StubLibrary
        }
        fn is_loaded(&self) -> bool {
            true
        }
        fn refresh_library(&self) -> Result<(), LibraryError> {
            Ok(())
        }
        fn get_albums(&self) -> Vec<Album> {
            vec![Self::album()]
        }
        fn get_artists(&self) -> Vec<Artist> {
            vec![Self::artist()]
        }
        fn get_album_by_artist_and_name(&self, _artist: &str, _album: &str) -> Option<Album> {
            None
        }
        fn get_album_by_id(&self, id: &Identifier) -> Option<Album> {
            (*id == Identifier::Numeric(7)).then(Self::album)
        }
        fn get_artist_by_name(&self, _name: &str) -> Option<Artist> {
            Some(Self::artist())
        }
        fn get_albums_by_artist_id(&self, _artist_id: &Identifier) -> Vec<Album> {
            vec![Self::album()]
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        /// As the real ones do: what was found is kept in the image cache.
        fn get_image(&self, identifier: String) -> Option<(Vec<u8>, String)> {
            if identifier != "album:7" {
                return None;
            }
            let mut data = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(600, 600).write_to(&mut data, image::ImageFormat::Png).unwrap();
            let found = (data.into_inner(), "image/png".to_string());
            let _ = crate::helpers::imagecache::store_album_cover("Stub Artist", "Stub Album", None, found.0.clone(), found.1.clone());
            Some(found)
        }
        /// Album 8 has no cover. Of any other nothing is known.
        fn find_image(&self, identifier: String) -> Result<Option<(Vec<u8>, String)>, LibraryError> {
            match self.get_image(identifier.clone()) {
                None if identifier != "album:8" => Err(LibraryError::ConnectionError("away".into())),
                found => Ok(found),
            }
        }
        fn library_version(&self) -> Option<String> {
            Some("42".to_string())
        }
        fn library_generation(&self) -> Option<String> {
            Some("g7".to_string())
        }
    }

    /// The smallest player that owns a library, so the handlers' controller
    /// lookup finds something to ask.
    struct StubPlayer;

    impl PlayerController for StubPlayer {
        fn get_capabilities(&self) -> PlayerCapabilitySet {
            PlayerCapabilitySet::empty()
        }
        fn get_song(&self) -> Option<Song> {
            None
        }
        fn get_queue(&self) -> Vec<Track> {
            Vec::new()
        }
        fn get_loop_mode(&self) -> LoopMode {
            LoopMode::None
        }
        fn get_playback_state(&self) -> PlaybackState {
            PlaybackState::Stopped
        }
        fn get_position(&self) -> Option<f64> {
            None
        }
        fn get_shuffle(&self) -> bool {
            false
        }
        fn get_player_name(&self) -> String {
            "stub".to_string()
        }
        fn get_player_id(&self) -> String {
            "stub".to_string()
        }
        fn get_last_seen(&self) -> Option<std::time::SystemTime> {
            None
        }
        fn send_command(&self, _command: PlayerCommand) -> bool {
            true
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn start(&self) -> bool {
            true
        }
        fn stop(&self) -> bool {
            true
        }
        fn get_library(&self) -> Option<Box<dyn LibraryInterface>> {
            Some(Box::new(StubLibrary))
        }
    }

    fn stub_client() -> Client {
        let mut controller = AudioController::new();
        controller.add_controller(Box::new(StubPlayer));

        let rocket = rocket::build()
            .manage(Arc::new(controller))
            .mount(
                "/api",
                rocket::routes![
                    get_library_info,
                    get_player_albums,
                    get_player_artists,
                    get_library_categories,
                    get_albums_by_category,
                    get_artist_by_name,
                    get_image,
                ],
            );
        Client::tracked(rocket).unwrap()
    }

    /// With the cache, as the daemon has it, every answer is still the one
    /// without it.
    #[test]
    fn a_list_from_the_cache_is_the_one_for_this_client() {
        let mut controller = AudioController::new();
        controller.add_controller(Box::new(StubPlayer));
        let rocket = rocket::build()
            .manage(Arc::new(controller))
            .manage(crate::api::listcache::ListCache::default())
            .mount("/api", rocket::routes![get_player_albums, get_player_artists, get_library_categories, get_albums_by_category]);
        let client = Client::tracked(rocket).unwrap();
        let get = |path: &str, prefix: Option<&'static str>, coding: &'static str| {
            let mut request = client.get(path.to_string()).header(Header::new("Accept-Encoding", coding));
            if let Some(prefix) = prefix {
                request = request.header(Header::new("X-Forwarded-Prefix", prefix));
            }
            let answer = request.dispatch();
            assert_eq!(answer.status(), Status::Ok, "{path}");
            assert_eq!(answer.headers().get_one("Content-Encoding").is_some(), coding == "gzip", "{path}");
            let data = answer.into_bytes().unwrap();
            if coding != "gzip" {
                return serde_json::from_slice::<serde_json::Value>(&data).unwrap();
            }
            serde_json::from_reader(flate2::read::GzDecoder::new(&data[..])).unwrap()
        };
        for path in ["albums", "artists", "categories", "albums/by-category/Rock", "albums/by-category/Jazz"] {
            let path = format!("/api/library/stub/{path}");
            for prefix in [None, Some("/api/audiocontrol"), None] {
                let plain = get_json(&path, prefix);
                assert_eq!(get(&path, prefix, "gzip"), plain, "{path} {prefix:?}");
                assert_eq!(get(&path, prefix, "gzip"), plain, "{path} {prefix:?}, again");
                assert_eq!(get(&path, prefix, "identity"), plain, "{path} {prefix:?}, unpacked");
            }
        }
    }

    /// GET `path`, optionally announcing a forwarded prefix, and parse the
    /// JSON body.
    fn get_json(path: &str, prefix: Option<&str>) -> serde_json::Value {
        let client = stub_client();
        let mut request = client.get(path.to_string());
        if let Some(prefix) = prefix {
            request = request.header(Header::new("X-Forwarded-Prefix", prefix.to_string()));
        }
        let response = request.dispatch();
        assert_eq!(response.status(), Status::Ok, "unexpected status for {}", path);
        serde_json::from_str(&response.into_string().unwrap()).unwrap()
    }

    #[test]
    fn the_albums_route_emits_the_forwarded_prefix() {
        let body = get_json("/api/library/stub/albums", Some("/api/audiocontrol"));
        assert_eq!(
            body["albums"][0]["cover_art"],
            "/api/audiocontrol/library/stub/image/album:7"
        );
    }

    #[test]
    fn the_albums_route_without_a_prefix_emits_the_internal_path() {
        let body = get_json("/api/library/stub/albums", None);
        assert_eq!(body["albums"][0]["cover_art"], "/api/library/stub/image/album:7");
    }

    #[test]
    fn the_artists_route_emits_the_forwarded_prefix() {
        let body = get_json("/api/library/stub/artists", Some("/api/audiocontrol"));
        let thumbs = &body["artists"][0]["thumb_url"];
        assert_eq!(thumbs[0], "/api/audiocontrol/coverart/artist/YWJj/image");
        // An external provider URL is not the daemon's to rewrite.
        assert_eq!(thumbs[1], "https://example.com/artist.png");
    }

    #[test]
    fn the_artists_route_without_a_prefix_emits_the_internal_path() {
        let body = get_json("/api/library/stub/artists", None);
        assert_eq!(body["artists"][0]["thumb_url"][0], "/api/coverart/artist/YWJj/image");
    }

    /// Browsers keep a cover for a year, so the first answer matters most.
    #[test]
    #[serial]
    fn a_cover_has_the_size_asked_for_from_the_first_time() {
        let dir = tempfile::TempDir::new().unwrap();
        crate::helpers::imagecache::ImageCache::initialize(dir.path()).unwrap();
        let client = stub_client();
        let width = |path: &str| {
            let answer = client.get(path.to_string()).dispatch();
            assert_eq!(answer.status(), Status::Ok);
            image::load_from_memory(&answer.into_bytes().unwrap()).unwrap().width()
        };
        assert_eq!(width("/api/library/stub/image/album:7?size=280"), 280);
        assert_eq!(width("/api/library/stub/image/album:7?size=280"), 280);
        assert_eq!(width("/api/library/stub/image/album:7"), 600);
        assert_eq!(width("/api/library/stub/image/album:7?size=800"), 600);
    }

    /// Looking for a cover in folders and files is slow, and a grid asks for
    /// all of them again on every visit.
    #[test]
    fn that_an_album_has_no_cover_is_remembered_for_a_while() {
        let client = stub_client();
        let missing = |path: &str| {
            let answer = client.get(path.to_string()).dispatch();
            assert_eq!(answer.status(), Status::NotFound, "{path}");
            answer.headers().get_one("Cache-Control").map(str::to_string)
        };
        assert_eq!(missing("/api/library/stub/image/album:8?size=280").as_deref(), Some("public, max-age=300"));
        // Not when the server is away: it may be back a moment later.
        assert_eq!(missing("/api/library/stub/image/album:9?size=280"), None);
        assert_eq!(missing("/api/library/stub/image/b.flac"), None);
        assert_eq!(missing("/api/library/nobody/image/album:8"), None);
    }

    /// The artist detail route serves the biography out of the library, with
    /// nothing fetched while the request is being answered.
    ///
    /// This is what replaced `LibraryEnricher::artist_detail`, which was a
    /// `GET /artist/<b64>` to the metadata daemon per request and one of the
    /// last two calls this daemon made across the seam. The stub library holds
    /// no enricher and could not reach one; if the route went back to merging
    /// something fetched, this fixture would still have to carry the biography
    /// for the assertion to pass, so what this pins is that the *library's* copy
    /// is what reaches the client.
    #[test]
    fn the_artist_detail_route_serves_what_the_library_holds() {
        let body = get_json("/api/library/stub/artist/by-name/Stub%20Artist", None);
        let meta = &body["artist"]["metadata"];
        assert_eq!(meta["biography"], "A stub biography.");
        assert_eq!(meta["biography_source"], "TheAudioDB");
        assert_eq!(meta["banner_url"][0], "https://example.com/banner.png");
    }

    /// An `artist:` image identifier is answered by naming the metadata side's
    /// own route, not by fetching from it.
    ///
    /// The `Location` is the same path the artist list puts in `thumb_url`, so
    /// a client following it lands where it would have gone anyway. Asserting
    /// the status *and* the header: a 302 to the wrong place is a 404 the
    /// client sees one hop later, and a 200 here would mean the fetch came
    /// back.
    #[test]
    fn an_artist_image_is_redirected_to_the_metadata_side() {
        let client = stub_client();
        let response = client
            .get("/api/library/stub/image/artist:Stub%20Artist")
            .dispatch();
        assert_eq!(response.status(), Status::Found);
        assert_eq!(
            response.headers().get_one("Location"),
            Some("/api/coverart/artist/U3R1YiBBcnRpc3Q/image")
        );
    }

    /// The redirect carries the request's prefix and the size that was asked
    /// for.
    ///
    /// Both matter and neither is cosmetic. An unprefixed `Location` behind
    /// nginx falls through to the SPA, which answers 200 with index.html — a
    /// broken image with a successful status. And `size` has to travel because
    /// the route it points at is the only one that ever resized artist art:
    /// `resize_via_cache` here answers for `album:` identifiers alone, so a
    /// `size` asked of this route was silently ignored before.
    #[test]
    fn the_artist_image_redirect_carries_the_prefix_and_the_size() {
        let client = stub_client();
        let response = client
            .get("/api/library/stub/image/artist:Stub%20Artist?size=200")
            .header(Header::new("X-Forwarded-Prefix", "/api/audiocontrol"))
            .dispatch();
        assert_eq!(response.status(), Status::Found);
        assert_eq!(
            response.headers().get_one("Location"),
            Some("/api/audiocontrol/coverart/artist/U3R1YiBBcnRpc3Q/image?size=200")
        );
    }

    /// A base64url identifier is decoded before the `artist:` prefix is looked
    /// for, because both libraries' own `get_image` decode one and a client may
    /// have sent either form.
    #[test]
    fn a_base64_artist_identifier_is_redirected_too() {
        let client = stub_client();
        let encoded = crate::helpers::url_encoding::encode_url_safe("artist:Stub Artist");
        let response = client
            .get(format!("/api/library/stub/image/{}", encoded))
            .dispatch();
        assert_eq!(response.status(), Status::Found);
        assert_eq!(
            response.headers().get_one("Location"),
            Some("/api/coverart/artist/U3R1YiBBcnRpc3Q/image")
        );
    }

    /// Only artist art is redirected. An `album:` identifier the stub library
    /// has no image for must still 404 rather than being sent somewhere.
    #[test]
    fn an_album_image_is_not_redirected() {
        let client = stub_client();
        let response = client.get("/api/library/stub/image/album:8").dispatch();
        assert_eq!(response.status(), Status::NotFound);
    }

    /// And an unknown player still 404s rather than being redirected to an
    /// image that has nothing to do with it. The redirect sits inside the
    /// player lookup for exactly this.
    #[test]
    fn an_artist_image_for_an_unknown_player_is_not_found() {
        let client = stub_client();
        let response = client
            .get("/api/library/nosuch/image/artist:Stub%20Artist")
            .dispatch();
        assert_eq!(response.status(), Status::NotFound);
    }

    #[test]
    fn a_single_artist_route_emits_the_forwarded_prefix() {
        let body = get_json(
            "/api/library/stub/artist/by-name/Stub%20Artist",
            Some("/api/audiocontrol"),
        );
        let thumbs = &body["artist"]["metadata"]["thumb_url"];
        assert_eq!(thumbs[0], "/api/audiocontrol/coverart/artist/YWJj/image");
        assert_eq!(thumbs[1], "https://example.com/artist.png");
    }

    #[test]
    fn a_single_artist_route_without_a_prefix_emits_the_internal_path() {
        let body = get_json("/api/library/stub/artist/by-name/Stub%20Artist", None);
        assert_eq!(
            body["artist"]["metadata"]["thumb_url"][0],
            "/api/coverart/artist/YWJj/image"
        );
    }

    // ---------------------------------------------------------------------
    // The artist list's thumbnails, end to end.
    //
    // A library carries no images of its own: everything the list route shows
    // in `thumb_url` arrived through an enrichment batch and was merged in by
    // `data::library::apply_batch`. These build a library the same way and
    // read the field back out of the JSON a client receives, because that
    // field disappearing from the wire is the whole failure being guarded
    // against, and no assertion about the structs in memory would catch it.
    // ---------------------------------------------------------------------

    /// A library whose artist metadata arrived the way a real one's does.
    /// "Pictured" was found an image; "Unpictured" was not, and a lookup that
    /// finds none writes nothing, which is how a client tells the two apart.
    struct EnrichedLibrary {
        artists: Vec<Artist>,
    }

    impl EnrichedLibrary {
        fn new() -> Self {
            use acr_types::enrichment::{ArtistSummary, EnrichmentBatch};
            use parking_lot::RwLock;
            use std::collections::HashMap;

            let bare = |name: &str| Artist {
                id: Identifier::String(name.to_string()),
                name: name.to_string(),
                is_multi: false,
                metadata: None,
            };
            let artists = RwLock::new(HashMap::from([
                ("Pictured".to_string(), bare("Pictured")),
                ("Unpictured".to_string(), bare("Unpictured")),
            ]));

            crate::data::library::apply_batch(
                &RwLock::new(HashMap::new()),
                &artists,
                &RwLock::new(acr_types::AlbumArtists::new()),
                crate::data::library::NewArtist::WithEmptyMetadata,
                &EnrichmentBatch {
                    library_generation: None,
                    artists: vec![
                        ArtistSummary {
                            name: "Pictured".to_string(),
                            // Both shapes the field takes: the daemon's own
                            // cover art URL, and a provider's own, which is
                            // not the daemon's to rewrite.
                            thumb_url: vec![
                                "/api/coverart/artist/YWJj/image".to_string(),
                                "https://example.com/artist.png".to_string(),
                            ],
                            ..Default::default()
                        },
                        ArtistSummary {
                            name: "Unpictured".to_string(),
                            ..Default::default()
                        },
                    ],
                    albums: vec![],
                },
            );

            EnrichedLibrary {
                artists: artists.into_inner().into_values().collect(),
            }
        }
    }

    impl LibraryInterface for EnrichedLibrary {
        fn new() -> Self {
            EnrichedLibrary::new()
        }
        fn is_loaded(&self) -> bool {
            true
        }
        fn refresh_library(&self) -> Result<(), LibraryError> {
            Ok(())
        }
        fn get_albums(&self) -> Vec<Album> {
            Vec::new()
        }
        fn get_artists(&self) -> Vec<Artist> {
            self.artists.clone()
        }
        fn get_album_by_artist_and_name(&self, _artist: &str, _album: &str) -> Option<Album> {
            None
        }
        fn get_album_by_id(&self, _id: &Identifier) -> Option<Album> {
            None
        }
        fn get_artist_by_name(&self, name: &str) -> Option<Artist> {
            self.artists.iter().find(|a| a.name == name).cloned()
        }
        fn get_albums_by_artist_id(&self, _artist_id: &Identifier) -> Vec<Album> {
            Vec::new()
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn get_image(&self, _identifier: String) -> Option<(Vec<u8>, String)> {
            None
        }
        fn library_version(&self) -> Option<String> {
            Some("1".to_string())
        }
    }

    struct EnrichedPlayer;

    impl PlayerController for EnrichedPlayer {
        fn get_capabilities(&self) -> PlayerCapabilitySet {
            PlayerCapabilitySet::empty()
        }
        fn get_song(&self) -> Option<Song> {
            None
        }
        fn get_queue(&self) -> Vec<Track> {
            Vec::new()
        }
        fn get_loop_mode(&self) -> LoopMode {
            LoopMode::None
        }
        fn get_playback_state(&self) -> PlaybackState {
            PlaybackState::Stopped
        }
        fn get_position(&self) -> Option<f64> {
            None
        }
        fn get_shuffle(&self) -> bool {
            false
        }
        fn get_player_name(&self) -> String {
            "enriched".to_string()
        }
        fn get_player_id(&self) -> String {
            "enriched".to_string()
        }
        fn get_last_seen(&self) -> Option<std::time::SystemTime> {
            None
        }
        fn send_command(&self, _command: PlayerCommand) -> bool {
            true
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn start(&self) -> bool {
            true
        }
        fn stop(&self) -> bool {
            true
        }
        fn get_library(&self) -> Option<Box<dyn LibraryInterface>> {
            Some(Box::new(EnrichedLibrary::new()))
        }
    }

    /// The artist list of the enriched player, sorted by name as the route
    /// sorts it: "Pictured" first, "Unpictured" second.
    fn enriched_artists_json() -> serde_json::Value {
        let mut controller = AudioController::new();
        controller.add_controller(Box::new(EnrichedPlayer));
        let rocket = rocket::build()
            .manage(Arc::new(controller))
            .mount("/api", rocket::routes![get_player_artists]);
        let client = Client::tracked(rocket).unwrap();

        let response = client.get("/api/library/enriched/artists").dispatch();
        assert_eq!(response.status(), Status::Ok);
        serde_json::from_str(&response.into_string().unwrap()).unwrap()
    }

    /// An enriched artist's thumbnail reaches the list route unchanged. This
    /// is the field the web interface reads to show an artist's picture.
    #[test]
    fn the_artists_route_serves_a_thumbnail_that_enrichment_carried() {
        let body = enriched_artists_json();
        assert_eq!(body["artists"][0]["name"], "Pictured");
        assert_eq!(
            body["artists"][0]["thumb_url"][0],
            "/api/coverart/artist/YWJj/image"
        );
        assert_eq!(
            body["artists"][0]["thumb_url"][1],
            "https://example.com/artist.png",
            "a provider's own URL reaches the client verbatim"
        );
    }

    /// An artist no image was found for serves an empty list, not a fabricated
    /// URL: the metadata side writes one only when a lookup found something,
    /// so the field's emptiness is the answer.
    #[test]
    fn the_artists_route_serves_no_thumbnail_for_an_artist_without_one() {
        let body = enriched_artists_json();
        assert_eq!(body["artists"][1]["name"], "Unpictured");
        assert_eq!(
            body["artists"][1]["thumb_url"],
            serde_json::json!([]),
            "an artist with no image must serve an empty list"
        );
    }

    // The validator has to name the prefix as well as the library's contents.
    // Sharing one token between the two routes lets the origin answer 304 for
    // a body the client does not hold - and every path in that body then
    // resolves to the web interface's index.html rather than to an image.

    fn etag(path: &str, prefix: Option<&str>) -> String {
        let client = stub_client();
        let mut request = client.get(path.to_string());
        if let Some(prefix) = prefix {
            request = request.header(Header::new("X-Forwarded-Prefix", prefix.to_string()));
        }
        let response = request.dispatch();
        response
            .headers()
            .get_one("ETag")
            .expect("a versioned library must emit an ETag")
            .to_string()
    }

    #[test]
    fn two_prefixes_do_not_share_one_validator() {
        let direct = etag("/api/library/stub/albums", None);
        let proxied = etag("/api/library/stub/albums", Some("/api/audiocontrol"));
        assert_ne!(direct, proxied);
        assert_ne!(
            etag("/api/library/stub/artists", None),
            etag("/api/library/stub/artists", Some("/api/audiocontrol"))
        );
    }

    #[test]
    fn one_prefix_gets_one_stable_validator() {
        assert_eq!(
            etag("/api/library/stub/albums", None),
            etag("/api/library/stub/albums", None)
        );
        assert_eq!(
            etag("/api/library/stub/albums", Some("/api/audiocontrol")),
            etag("/api/library/stub/albums", Some("/api/audiocontrol"))
        );
    }

    #[test]
    fn a_validator_from_another_prefix_does_not_win_a_304() {
        let direct = etag("/api/library/stub/albums", None);
        let client = stub_client();
        let response = client
            .get("/api/library/stub/albums")
            .header(Header::new("X-Forwarded-Prefix", "/api/audiocontrol"))
            .header(Header::new("If-None-Match", direct))
            .dispatch();
        assert_eq!(
            response.status(),
            Status::Ok,
            "a token from the direct route must not satisfy a proxied request"
        );
        let body: serde_json::Value =
            serde_json::from_str(&response.into_string().unwrap()).unwrap();
        assert_eq!(
            body["albums"][0]["cover_art"],
            "/api/audiocontrol/library/stub/image/album:7"
        );
    }

    #[test]
    fn the_matching_validator_still_wins_a_304() {
        // The prefix component must not defeat revalidation for a client that
        // stayed on one route.
        let proxied = etag("/api/library/stub/albums", Some("/api/audiocontrol"));
        let client = stub_client();
        let response = client
            .get("/api/library/stub/albums")
            .header(Header::new("X-Forwarded-Prefix", "/api/audiocontrol"))
            .header(Header::new("If-None-Match", proxied))
            .dispatch();
        assert_eq!(response.status(), Status::NotModified);
    }

    /// `library_generation` is what a caller names in an enrichment batch, so
    /// unlike `library_version` it must reach the client as the library's own
    /// token: a prefixed one would never match what the library holds and every
    /// batch naming it would be refused.
    #[test]
    fn the_polled_library_generation_carries_no_prefix() {
        let direct = get_json("/api/library/stub", None);
        let proxied = get_json("/api/library/stub", Some("/api/audiocontrol"));

        assert_eq!(direct["library_generation"], "g7");
        assert_eq!(
            direct["library_generation"], proxied["library_generation"],
            "the generation is the library's own token, whatever route reached it"
        );
        assert_ne!(
            direct["library_version"], proxied["library_version"],
            "while the version, being a validator, still varies with the prefix"
        );
    }

    /// A backend that cannot track reloads omits the field rather than sending
    /// null: that absence is what tells a caller to name no generation in its
    /// batches.
    #[test]
    fn a_library_without_a_generation_omits_the_field() {
        let body = serde_json::to_value(LibraryResponse {
            player_name: "x".to_string(),
            player_id: "x".to_string(),
            has_library: true,
            is_loaded: true,
            albums_count: 0,
            artists_count: 0,
            tracks_count: 0,
            supports_delete: false,
            library_version: None,
            library_generation: None,
        })
        .unwrap();

        assert!(body.get("library_generation").is_none());
        assert!(body.get("library_version").is_none());
    }

    #[test]
    fn the_polled_library_version_tracks_the_same_prefix_as_the_etags() {
        // doc/api.md tells clients to poll this instead of revalidating each
        // list. If it omitted the prefix, a client whose route changed would
        // poll, see no change, and never re-fetch.
        let direct = get_json("/api/library/stub", None);
        let proxied = get_json("/api/library/stub", Some("/api/audiocontrol"));
        assert_ne!(direct["library_version"], proxied["library_version"]);

        // And it must be the component the ETag carries, not some other one.
        let tag = etag("/api/library/stub/albums", Some("/api/audiocontrol"));
        let version = proxied["library_version"].as_str().unwrap();
        assert!(
            tag.contains(version),
            "the ETag {} should be built from the polled token {}",
            tag,
            version
        );
    }
}
