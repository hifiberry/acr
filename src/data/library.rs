use std::collections::HashMap;
use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use parking_lot::RwLock;
use log::warn;
use acr_types::enrichment::{
    merge_genres, Applied, EnrichmentBatch, EnrichmentError, EnrichmentSink,
};
use acr_types::{AlbumArtists, ArtistMeta};
use crate::data::album::Album;
use crate::data::artist::Artist;
use crate::data::Identifier;

//
// Library Error Definition
//

/// Generic error type for library operations
#[derive(Debug)]
pub enum LibraryError {
    /// Connection error
    ConnectionError(String),
    /// Query error
    QueryError(String),
    /// Internal library error
    InternalError(String),
    /// Data format error
    FormatError(String),
}

impl std::fmt::Display for LibraryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LibraryError::ConnectionError(msg) => write!(f, "Connection error: {}", msg),
            LibraryError::QueryError(msg) => write!(f, "Query error: {}", msg),
            LibraryError::InternalError(msg) => write!(f, "Internal error: {}", msg),
            LibraryError::FormatError(msg) => write!(f, "Format error: {}", msg),
        }
    }
}

impl Error for LibraryError {}

//
// Library Version Counter
//

/// The change counter behind the library ETags, and the reload counter behind
/// the enrichment staleness check.
///
/// Two counters under one nonce: `counter`, whose token is the list ETags'
/// validator, and `generation`, whose token says which loaded library the
/// contents belong to. See each field for why one cannot do both jobs.
///
/// Lives here, not in `acr-types`: the metadata crate never touches it — it
/// hands back an `Option<String>` token in `EnrichmentBatch`/`Applied`, and
/// the bumps happen on the player side (see `MPDLibrary::apply` and
/// `MPDLibrary::refresh_library`). Nothing outside this package constructs or
/// reads one.
///
/// Cloning shares the counter: the library keeps one handle and hands clones to
/// the background updaters that mutate it, so a bump from any of them is visible
/// to the endpoints that serve the validator.
#[derive(Debug, Clone)]
pub struct LibraryVersion {
    /// Distinguishes this counter from every other one that has ever existed.
    ///
    /// Without it the counter resets to 0 on restart and climbs back through
    /// values it already issued, so a client could be told 304 for content that
    /// changed. This is a random half, defending across restarts, plus a
    /// process-monotonic sequence appended below, defending within a process:
    /// two independently constructed counters in one process cannot share a
    /// nonce even in the (already astronomically unlikely) case that the
    /// random halves collide.
    nonce: String,
    counter: Arc<AtomicU64>,
    /// Counts *reloads* of the library, not changes to it.
    ///
    /// One nonce, two counters, because the two answer different questions and
    /// the same token cannot answer both. `counter` answers "has anything a
    /// client can see changed", which an enrichment merge does; `generation`
    /// answers "was the library rebuilt", which a merge does not. A batch of
    /// enrichment results is unmergeable only in the second case: the albums
    /// and artists it describes are gone. Checking it against `counter` would
    /// refuse a batch because of the previous batch's own bump — with two
    /// sweeps running against one library, the first artist batch would make
    /// the album sweep's first batch look stale.
    ///
    /// It shares the nonce for the same reason `counter` has one: a generation
    /// held by a caller across a restart of this daemon must not match the
    /// generation of the library that comes back.
    generation: Arc<AtomicU64>,
}

impl Default for LibraryVersion {
    fn default() -> Self {
        Self::new()
    }
}

/// Process-wide sequence handed out to each `LibraryVersion::new()` call, so
/// two counters constructed in the same process are guaranteed a distinct
/// nonce regardless of what `rand::random` returns. This only has to make
/// each call to `new()` observe a value no other call observes - it is not
/// read or written anywhere near the request-serving hot path that the
/// version counter itself is on - so ordering weaker than the counter's own
/// `SeqCst` is fine here.
static NONCE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

impl LibraryVersion {
    pub fn new() -> Self {
        let sequence = NONCE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Self {
            nonce: format!("{:08x}-{:x}", rand::random::<u32>(), sequence),
            counter: Arc::new(AtomicU64::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The current value.
    pub fn get(&self) -> u64 {
        self.counter.load(Ordering::SeqCst)
    }

    /// Record that the library changed.
    ///
    /// Called as close to the mutation as the code allows. A mutation that does
    /// not bump serves stale data to every client holding a cached list, and no
    /// test can detect that, so proximity to the write is the only guard.
    pub fn bump(&self) {
        self.counter.fetch_add(1, Ordering::SeqCst);
    }

    /// The opaque validator for the library's current contents.
    ///
    /// Compare for equality only. It is not ordered and carries no arithmetic
    /// meaning; a caller that stripped the nonce to compare counters would
    /// reintroduce the stale-serve this design removes.
    pub fn token(&self) -> String {
        format!("{}-{}", self.nonce, self.get())
    }

    /// Record that the library was *reloaded* — that its maps were emptied and
    /// are being rebuilt.
    ///
    /// This must be called from exactly one place: next to the statement that
    /// clears the maps, so the two cannot drift apart. Both failure modes are
    /// silent. A bump anywhere else refuses a batch computed against a
    /// perfectly current library, and enrichment then stops for good, because
    /// the sweep does not restart on a refusal. A missing bump merges results
    /// computed against the *previous* library into the new one, which is the
    /// exact write the refusal exists to prevent.
    ///
    /// It is deliberately not called by [`Self::bump`]: a merge changes the
    /// library's contents without reloading it.
    pub fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// The opaque token naming the library's current generation.
    ///
    /// Compare for equality only, like [`Self::token`]. The `g` keeps it from
    /// ever being equal to a version token of the same counter, so a caller
    /// that confused the two gets a refusal rather than a silent merge.
    pub fn generation_token(&self) -> String {
        format!("{}-g{}", self.nonce, self.generation.load(Ordering::SeqCst))
    }
}

//
// Enrichment merge
//

// **The lock order for a library's three maps, and the one rule that keeps it
// honest.**
//
// A backend holds three: `albums`, `artists` and `album_artists`. Where two are
// needed at once the order is **`albums`, then `artists`, then
// `album_artists`** -- the order both backends take them in `create_artists`.
//
// **`parking_lot`'s `RwLock` is task-fair: a queued writer blocks new
// readers.** So a *read* guard is not a free pass, and reasoning that says
// "these are only reads, they cannot deadlock" is wrong -- an earlier version
// of this file said exactly that. Three threads close a cycle that two cannot:
//
// | thread | holds | waits for |
// |---|---|---|
// | a merge holding the album map | `albums` read | `album_artists` write |
// | a library reload | -- | `albums` write, queued behind that read |
// | `get_albums_by_artist_id` | `album_artists` read | `albums` read, queued behind the writer |
//
// `parking_lot` has no timeout, so that is permanent, and the window is as long
// as the merge's loop -- it grows with the library. Two consequences are
// designed in rather than commented on:
//
// - **`apply_splits` holds no two of the three at once.** It plans under
//   `albums` alone, releases it, and applies under `artists` and
//   `album_artists`. `a_merge_does_not_hold_the_album_map_while_it_writes`
//   fails if the two phases are put back together, which a comment could not
//   make happen.
// - **Nothing holds `album_artists` while it acquires `albums`.** The album
//   lookups by artist take the mapping, copy the ids they need, drop it, and
//   only then read the album map -- so the inversion in the table above is
//   removed rather than worked around. That costs nothing: the mapping already
//   returned an owned set, so this only shortens a guard's lifetime.
//
// **This cycle predates enrichment.** `create_artists` has always held `albums`
// read across both writes, so the same three roles close it with no batch
// involved -- but the thread waiting for `albums` write has to be a *second
// reload*, since `refresh_library` holds the only write. That is reachable:
// `POST /api/library/<p>/refresh` runs the reload inline on the request thread,
// MPD's database-update handling spawns further reload threads, and nothing
// serialises them -- `library_loaded` and `loading_progress` are set, never
// held. So two overlapping refreshes plus one artist-page request were enough,
// before any of this existed. Removing the inversion closes that one too, and
// it is worth recording against the older code rather than against enrichment.
//
// What is *not* fixed here is that reloads are unserialised in the first place.
// Nothing in this file can fix that, and it is a separate hazard: two reloads
// racing each other rebuild the same maps concurrently.
//
// This is stated here rather than beside one lock because it is a property of
// the set. `helpers::global_volume` states the same kind of rule for the pair
// it owns.


/// The check every backend makes before merging an enrichment batch.
///
/// Lives here for the same reason [`apply_batch`] does: two backends must not
/// drift into disagreeing about when a batch is refused. What each backend
/// supplies is its own `current` generation — `None` from one that cannot track
/// reloads, which then refuses every batch that names a generation, because it
/// cannot honour the claim.
///
/// A batch naming no generation makes no claim and is applied as it arrives.
/// The comparison is against the *generation* and never the version: the
/// version moves on every merge, this batch's own included, so comparing
/// against it would refuse the second batch of any sweep and every batch of a
/// second sweep running alongside the first.
pub fn check_generation(
    batch: &EnrichmentBatch,
    current: Option<String>,
) -> Result<(), EnrichmentError> {
    if batch.library_generation.is_some() && batch.library_generation != current {
        return Err(EnrichmentError::Stale {
            current_generation: current,
        });
    }
    Ok(())
}

// `split_questions` stood here: it read a library's albums for the
// album-artist strings the loader had split and offered each as a
// `split_only` reference, so a sweep could say whether the split was right.
//
// Its only caller was `request_enrichment` on the two backends, which handed
// the list to an injected enricher -- the main daemon calling the metadata
// daemon. The metadata side builds the same list for itself now, from the
// `album_artist` field each album carries in `GET /api/library/<p>/albums`,
// including the same two filters: an empty name is skipped, and a name the
// library already holds as an artist is not asked about twice because its own
// summary already carries the claim. Both are tested in
// `audiocontrol_metadata::library_puller`.

/// What a backend gives an artist it has only just learned about.
///
/// [`apply_batch`] creates artists: a split names artists the library does not
/// hold yet. The two backends have never agreed on what an artist nothing is
/// known about looks like — MPD gives every album artist an `ArtistMeta`, empty
/// if need be, because that is what its artist routes have always served, while
/// LMS leaves such an artist with none at all — so the convention is passed in
/// rather than chosen here, where choosing would silently change one backend's
/// output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewArtist {
    /// MPD's convention: `"metadata": {}` rather than `"metadata": null`.
    WithEmptyMetadata,
    /// LMS's convention: no metadata until a lookup has something to say.
    WithoutMetadata,
}

/// The id `create_artists` would give an artist of this name, so an artist
/// created by a split is indistinguishable from one created by a load.
///
/// Both backends hash the name with `DefaultHasher` and store the result as
/// `Identifier::Numeric`. That has to be reproduced rather than invented: the
/// album-artist mapping is keyed by artist id, and a reload rebuilds the same
/// artist from the same name — an id that did not match would make the
/// mapping's entries unreachable from the artist the next load creates.
fn artist_id_for(name: &str) -> Identifier {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    Identifier::Numeric(hasher.finish())
}

/// What [`apply_splits`] changed.
#[derive(Default)]
struct SplitsApplied {
    /// Albums whose artist list was rewritten.
    albums: usize,
    /// Artists created, plus artists removed for having no album left.
    artists: usize,
}

/// The most artists one album-artist string may be said to split into.
///
/// A claim naming more than this is not a split, it is a malformed batch, and
/// applying part of one is worse than applying none: the batch is a route a
/// client can call, and each name it carries becomes an entry in the library's
/// artist list. Generous on purpose -- the longest real credits run to a
/// handful.
const MAX_SPLIT_PARTS: usize = 32;

/// The longest artist name a split may introduce, in bytes.
///
/// Long enough for the longest real band name plus room to spare, short enough
/// that a claim cannot fill the artist list with megabyte keys.
const MAX_SPLIT_NAME_BYTES: usize = 256;

/// Check one `split_into` claim and normalise it, or reject it whole.
///
/// **A malformed claim is refused entirely rather than partly applied**, which
/// is the whole point. `["", "  ", "Simon"]` half-applied leaves two blank-named
/// artists in the library and drops the artist that was there; refused, the
/// loader's own split stands, which is the answer this field's `None` already
/// means. The batch arrives on a route a client can call, so this is where the
/// library stops trusting it.
///
/// Names are trimmed, because a metadata daemon's own splitter trims and one
/// that did not would otherwise create " Simon" beside "Simon". Repeats are
/// dropped silently: naming an artist twice is not information, and an album
/// cannot list one twice.
fn normalise_claim(name: &str, parts: &[String]) -> Option<Vec<String>> {
    if parts.len() > MAX_SPLIT_PARTS {
        warn!(
            "ignoring a split claim for '{}': {} parts is more than a name can split into",
            name,
            parts.len()
        );
        return None;
    }
    let mut normalised: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            warn!(
                "ignoring a split claim for '{}': it names an empty artist",
                name
            );
            return None;
        }
        if trimmed.len() > MAX_SPLIT_NAME_BYTES {
            warn!(
                "ignoring a split claim for '{}': one part is {} bytes long",
                name,
                trimmed.len()
            );
            return None;
        }
        if !normalised.iter().any(|kept| kept == trimmed) {
            normalised.push(trimmed.to_string());
        }
    }
    // Unreachable while `apply_splits` filters empty lists out first, and kept
    // so that this function alone is safe to call: an empty artist list is not
    // something a split can produce.
    if normalised.is_empty() {
        return None;
    }
    Some(normalised)
}

/// One album the batch claims a different artist list for.
///
/// Carries the album's `artists` handle rather than a key into the album map,
/// which is what lets the map's lock be released before anything is written --
/// see the lock-order note above.
///
/// A reload landing between the two phases is possible and is not refused: the
/// generation check runs once at the top of `apply`, before any of this, so it
/// rejects a batch computed against an older generation but cannot reject a
/// rebuild that starts afterwards. What that costs is smaller than it looks,
/// and it is worth being exact rather than calling it harmless. The `Arc` keeps
/// the album's list alive, so that write lands on a vector nothing reads any
/// more. The other two writes are *not* orphaned: `reset_albums_for_reload`
/// clears the album map alone, the artist map and the artist-album mapping are
/// never cleared, and album ids are deterministic, so those edits reach the
/// rebuilt library. The visible result is a divergence -- an artist listed with
/// an album whose own `artists` field still reads the unsplit name.
///
/// Two things bound it. The library already tolerates exactly this staleness,
/// since neither of those two structures is ever cleared on a reload, so
/// orphaned entries survive every rebuild regardless. And it converges: the
/// unsplit name is back in the artist map after the reload, so it rides the
/// next sweep as an ordinary summary carrying the same claim, and the next
/// batch applies it to the live handle.
struct PlannedSplit {
    album_id: Identifier,
    artists: Arc<parking_lot::Mutex<Vec<String>>>,
    parts: Vec<String>,
}

/// The key an album is stored under in a library's album map.
///
/// It is the album's id because that is the only thing about an album that is
/// unique: keyed by name, the second "Greatest Hits" replaced the first and
/// took its tracks with it.
pub fn album_map_key(album: &Album) -> String {
    album.id.to_string()
}

/// Rewrite album artist lists the enrichment batch says were split wrongly.
///
/// A loader splits an album-artist string on separators alone. That is right
/// for "Simon & Garfunkel" and wrong for "Emerson, Lake & Palmer", and no
/// amount of separator configuration can tell the two apart -- so the loader
/// guesses, records the string it was given in [`Album::artists_flat`], and the
/// enrichment sweep corrects it here.
///
/// **The album is found by that recorded string and not by its artist list.**
/// The list is what has to be corrected, and it has already lost the
/// information needed to find it: three artists "Emerson", "Lake" and "Palmer"
/// cannot be turned back into the name they came from, because splitting drops
/// the separators. The recorded string is the only thing both directions have
/// in common, which is what lets one rule serve both -- a name wrongly kept
/// whole and a name wrongly divided are the same operation against it.
///
/// An album whose `artists_flat` is `None` is left alone. Nothing claims a
/// split for a string that was never recorded, and a library built by some
/// other path than the two loaders keeps whatever it has.
///
/// **Two phases, and the split between them is a lock-order requirement rather
/// than tidiness.** The plan is collected under the album map alone; the map is
/// then released, and only then are the artist map and the album-artist mapping
/// taken. Holding the album map across the write closes a three-thread deadlock
/// with a library reload and `get_albums_by_artist_id` -- see the lock-order
/// note above, and the test named there.
fn apply_splits(
    albums: &RwLock<HashMap<String, Album>>,
    artists: &RwLock<HashMap<String, Artist>>,
    album_artists: &RwLock<AlbumArtists>,
    new_artist: NewArtist,
    batch: &EnrichmentBatch,
) -> SplitsApplied {
    let mut result = SplitsApplied::default();

    // Only names with a positive claim. `None` makes none, and an empty list
    // is not a claim either -- it would name an album with no artists at all,
    // which is not something a split can produce. What survives is also
    // normalised, and a claim that cannot be is dropped whole.
    let claims: HashMap<&str, Vec<String>> = batch
        .artists
        .iter()
        .filter_map(|a| match a.split_into.as_deref() {
            Some(parts) if !parts.is_empty() => {
                normalise_claim(&a.name, parts).map(|parts| (a.name.as_str(), parts))
            }
            _ => None,
        })
        .collect();
    if claims.is_empty() {
        return result;
    }

    // Phase one: plan, under the album map and nothing else.
    //
    // The album's own `artists` mutex is deliberately *not* taken here. It is
    // what phase two blocks on when something else holds it, and taking it in
    // both phases would put the album map back in that wait.
    let plan: Vec<PlannedSplit> = {
        let albums = albums.read();
        albums
            .values()
            .filter_map(|album| {
                let recorded = album.artists_flat.as_deref()?;
                let parts = claims.get(recorded)?;
                Some(PlannedSplit {
                    album_id: album.id.clone(),
                    artists: album.artists.clone(),
                    parts: parts.clone(),
                })
            })
            .collect()
    };
    if plan.is_empty() {
        return result;
    }

    // Phase two: apply, with the album map released.
    let mut artists = artists.write();
    let mut mapping = album_artists.write();

    // Names this pass took off an album. Only these are considered for
    // removal afterwards: an artist with no albums that this pass did not
    // touch is somebody else's business.
    let mut dropped: Vec<String> = Vec::new();

    for planned in &plan {
        let mut current = planned.artists.lock();
        if current.as_slice() == planned.parts.as_slice() {
            continue;
        }

        for name in current.iter() {
            if !planned.parts.contains(name) {
                let id = artists
                    .get(name)
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| artist_id_for(name));
                mapping.remove_mapping(&planned.album_id, &id);
                dropped.push(name.clone());
            }
        }
        for name in planned.parts.iter() {
            if current.contains(name) {
                continue;
            }
            let id = match artists.get(name).map(|existing| existing.id.clone()) {
                Some(existing) => existing,
                None => {
                    let id = artist_id_for(name);
                    artists.insert(
                        name.clone(),
                        Artist {
                            id: id.clone(),
                            name: name.clone(),
                            is_multi: false,
                            metadata: match new_artist {
                                NewArtist::WithEmptyMetadata => Some(ArtistMeta::new()),
                                NewArtist::WithoutMetadata => None,
                            },
                        },
                    );
                    result.artists += 1;
                    id
                }
            };
            mapping.add_mapping(planned.album_id.clone(), id);
        }

        *current = planned.parts.clone();
        result.albums += 1;
    }

    // An artist the split took off its last album is a name no album refers to
    // any more. Leaving it would show it in the artist list with no albums,
    // which is exactly the phantom "Emerson" that a wrong split produced.
    for name in dropped {
        let Some(artist) = artists.get(&name) else {
            continue;
        };
        if mapping.count_albums_for_artist(&artist.id) == 0 {
            artists.remove(&name);
            result.artists += 1;
        }
    }

    result
}

/// Merge one enrichment batch into a library's album and artist maps.
///
/// Every backend that implements `EnrichmentSink` calls this. The rules a
/// client can observe — what replaces what, what counts as a change, how an
/// album in the batch is found in a map keyed by name — live here once, so two
/// backends cannot drift into merging the same batch differently.
///
/// The caller keeps two decisions this function cannot make: the staleness
/// check of the batch against its own library generation (only it knows
/// whether it has one),
/// and what to do with the `bool` returned here, which says whether anything a
/// client can observe changed. A backend that tracks a version bumps it exactly
/// once when that is true, and never when it is false: a mutation that does not
/// bump serves stale lists, and a bump without a mutation invalidates every
/// client's cache for nothing.
///
/// Merging happens in place, under one write lock per map, which is what makes
/// a batch idempotent within itself: a repeated entry is compared against what
/// the earlier one already wrote, so it merges once and is counted once.
///
/// Artist splits are applied first, before the per-artist metadata merge. That
/// ordering is what lets a rejoin pick up its own metadata in the same batch:
/// the split creates the artist "Emerson, Lake & Palmer", and the merge that
/// follows finds it and stores the MBID and genres the same summary carried.
///
/// The counts a split contributes to `Applied` are its own: an album whose
/// artist list was rewritten counts in `albums`, and an artist created or
/// removed counts in `artists`. They are a report of how much was applied, not
/// a count of genre merges, and a caller reads them as such.
pub fn apply_batch(
    albums: &RwLock<HashMap<String, Album>>,
    artists: &RwLock<HashMap<String, Artist>>,
    album_artists: &RwLock<AlbumArtists>,
    new_artist: NewArtist,
    batch: &EnrichmentBatch,
) -> (Applied, bool) {
    let mut applied = Applied::default();
    let mut changed = false;

    let split = apply_splits(albums, artists, album_artists, new_artist, batch);
    applied.albums += split.albums;
    applied.artists += split.artists;
    changed |= split.albums > 0 || split.artists > 0;

    if !batch.albums.is_empty() {
        let mut albums = albums.write();
        // A batch carries ids. The loaders key the map by id as well
        // (`album_map_key`), but nothing here relies on that: the index below
        // is built from the albums themselves, so a map filled any other way
        // is matched just the same.
        //
        // Matching by id still has to happen without an O(n) scan per batch
        // entry: on a 10 000-album library, `values_mut().find(...)` per
        // incoming album turns a 50-entry batch into 500 000 allocating
        // comparisons under this write lock, ~200 times over a full sweep.
        // Building the id -> name index once per batch keeps the per-entry
        // cost at a hash lookup.
        let id_to_key: HashMap<String, String> = albums
            .iter()
            .map(|(name, album)| (album.id.to_string(), name.clone()))
            .collect();

        for incoming in &batch.albums {
            let Some(name) = id_to_key.get(&incoming.id) else {
                continue;
            };
            if let Some(album) = albums.get_mut(name) {
                if merge_genres(&mut album.genres, &incoming.genres) {
                    applied.albums += 1;
                    changed = true;
                }
            }
        }
    }

    if !batch.artists.is_empty() {
        let mut artists = artists.write();
        for incoming in &batch.artists {
            let Some(artist) = artists.get_mut(&incoming.name) else {
                continue;
            };
            // A summary that says several artists share this name and carries
            // nothing else is one whose metadata the lookup cleared: nothing
            // it found describes a single artist, so there is nothing to say
            // about one. Such an entry keeps no metadata at all rather than an
            // empty one, which is the `"metadata": null` the artist routes
            // have always served for it.
            //
            // "Carries nothing else" has to name every field a summary can
            // carry, or the clause stops meaning what it says: a summary
            // holding only a biography would be read as empty and have the
            // biography dropped along with the metadata it was the only member
            // of.
            if incoming.is_multi
                && incoming.mbid.is_empty()
                && incoming.genres.is_empty()
                && incoming.thumb_url.is_empty()
                && incoming.banner_url.is_empty()
                && incoming.biography.is_none()
                && incoming.biography_source.is_none()
            {
                if artist.metadata.is_some() || !artist.is_multi {
                    applied.artists += 1;
                    changed = true;
                }
                artist.metadata = None;
                artist.is_multi = true;
                continue;
            }

            // `Artist`'s own `PartialEq` compares ids only — that is identity,
            // not content — so the change check names the fields a summary
            // carries. `metadata` appearing at all is one of them: a client
            // sees `null` become `{}`.
            let was_multi = artist.is_multi;
            let had_metadata = artist.metadata.is_some();
            let meta = artist.metadata.get_or_insert_with(ArtistMeta::new);
            let mbid_changed = meta.mbid != incoming.mbid;
            let genres_changed = meta.genres != incoming.genres;
            let thumbs_changed = meta.thumb_url != incoming.thumb_url;
            let banners_changed = meta.banner_url != incoming.banner_url;
            let biography_changed = meta.biography != incoming.biography
                || meta.biography_source != incoming.biography_source;
            meta.mbid = incoming.mbid.clone();
            meta.genres = incoming.genres.clone();
            // Stored as given, empty included: the metadata side writes a
            // thumbnail URL only when a lookup found an image, so an empty
            // list is the answer "there is none" and the artist list route
            // serves it as such.
            meta.thumb_url = incoming.thumb_url.clone();
            // The three fields the artist *detail* routes serve, applied the
            // same way and for the same reason. They used to be fetched per
            // request from the metadata daemon and merged over what the library
            // held; the fetch is gone, so what the library holds is now the
            // whole answer and a sweep's `None` is "there is none" rather than
            // "ask again".
            meta.banner_url = incoming.banner_url.clone();
            meta.biography = incoming.biography.clone();
            meta.biography_source = incoming.biography_source.clone();
            artist.is_multi = incoming.is_multi;

            if !had_metadata
                || mbid_changed
                || genres_changed
                || thumbs_changed
                || banners_changed
                || biography_changed
                || was_multi != incoming.is_multi
            {
                applied.artists += 1;
                changed = true;
            }
        }
    }

    (applied, changed)
}

//
// Library Interface Definition
//

/// How well an artist name matched during a fuzzy search
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtistMatchType {
    /// Exact case-sensitive match
    Exact,
    /// Case-insensitive match (different casing only)
    CaseInsensitive,
    /// Fuzzy/similarity match (typos or slight differences)
    Fuzzy,
}

/// Result of a fuzzy artist search, including the match quality
#[derive(Debug, Clone)]
pub struct ArtistMatch {
    pub artist: Artist,
    pub match_type: ArtistMatchType,
    /// Similarity score 0.0–1.0; always 1.0 for Exact/CaseInsensitive
    pub score: f64,
}

/// Common trait for music library interfaces
/// The size of a library, as `LibraryInterface::counts` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LibraryCounts {
    pub albums: usize,
    pub artists: usize,
    pub tracks: usize,
}

/// The artist `name` means, in the order [`LibraryInterface::find_artist_fuzzy`]
/// describes.
pub fn best_artist_match(artists: &[Artist], name: &str) -> Option<ArtistMatch> {
    // Exact match
    if let Some(artist) = artists.iter().find(|a| a.name == name) {
        return Some(ArtistMatch { artist: artist.clone(), match_type: ArtistMatchType::Exact, score: 1.0 });
    }
    // Case-insensitive match
    let name_lower = name.to_lowercase();
    if let Some(artist) = artists.iter().find(|a| a.name.to_lowercase() == name_lower) {
        return Some(ArtistMatch { artist: artist.clone(), match_type: ArtistMatchType::CaseInsensitive, score: 1.0 });
    }
    // Fuzzy match (Jaro-Winkler)
    const THRESHOLD: f64 = 0.85;
    artists.iter()
        .map(|a| (strsim::jaro_winkler(&name_lower, &a.name.to_lowercase()), a))
        .filter(|(score, _)| *score >= THRESHOLD)
        .max_by(|(s1, _), (s2, _)| s1.partial_cmp(s2).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(score, artist)| ArtistMatch {
            artist: artist.clone(),
            match_type: ArtistMatchType::Fuzzy,
            score,
        })
}

pub trait LibraryInterface {
    /// Create a new library instance with default connection parameters
    fn new() -> Self where Self: Sized;
    
    /// Check if the library data is loaded
    fn is_loaded(&self) -> bool;
    
    /// Refresh the library by loading all albums and artists into memory
    fn refresh_library(&self) -> Result<(), LibraryError>;
    
    /// Get all albums
    fn get_albums(&self) -> Vec<Album>;
    
    /// Get all artists
    fn get_artists(&self) -> Vec<Artist>;
    
    /// All artists, each with the number of its albums.
    ///
    /// For a backend that is asked over a line: one question instead of one
    /// per artist.
    fn list_artists(&self) -> Result<Vec<(Artist, usize)>, LibraryError> {
        Ok(self
            .get_artists()
            .into_iter()
            .map(|artist| {
                let count = self.album_count_for_artist(&artist.id);
                (artist, count)
            })
            .collect())
    }

    /// All albums, or why they cannot be read. A list that could not be read
    /// must not be served as an empty library, least of all with a validator.
    fn list_albums(&self) -> Result<Vec<Album>, LibraryError> {
        Ok(self.get_albums())
    }

    /// Get artist by MusicBrainz ID
    fn get_artist_by_mbid(&self, mbid: &str) -> Option<Artist> {
        self.get_artists()
            .into_iter()
            .find(|artist| artist.metadata.as_ref().is_some_and(|meta| meta.mbid.iter().any(|id| id == mbid)))
    }

    /// Get artist by ID
    fn get_artist_by_id(&self, id: &Identifier) -> Option<Artist> {
        self.get_artists().into_iter().find(|artist| &artist.id == id)
    }

    /// Get album by artist and album name
    fn get_album_by_artist_and_name(&self, artist: &str, album: &str) -> Option<Album>;
    
    /// Get album by ID
    fn get_album_by_id(&self, id: &Identifier) -> Option<Album>;
    
    /// Get artist by name
    fn get_artist_by_name(&self, name: &str) -> Option<Artist>;

    /// Find artist with fuzzy matching.
    ///
    /// Tries in order:
    /// 1. Exact case-sensitive match → `ArtistMatchType::Exact`
    /// 2. Case-insensitive match     → `ArtistMatchType::CaseInsensitive`
    /// 3. Jaro-Winkler similarity ≥ 0.85 (best score wins) → `ArtistMatchType::Fuzzy`
    ///
    /// Default behaviour (no `fuzzy`) is unchanged – call `get_artist_by_name` instead.
    fn find_artist_fuzzy(&self, name: &str) -> Option<ArtistMatch> {
        best_artist_match(&self.get_artists(), name)
    }

    /// Get albums by artist ID
    fn get_albums_by_artist_id(&self, artist_id: &Identifier) -> Vec<Album>;

    /// Number of albums attributed to an artist.
    ///
    /// The default materialises the artist's albums and counts them. Backends
    /// that keep an album-artist index should override this: callers such as
    /// the artist list endpoint ask once per artist, so a default that walks
    /// the library each time makes that endpoint quadratic.
    fn album_count_for_artist(&self, artist_id: &Identifier) -> usize {
        self.get_albums_by_artist_id(artist_id).len()
    }
    
    /// How many albums, artists and tracks the library holds.
    ///
    /// The default counts what `get_albums` and `get_artists` hand out, which
    /// copies the whole library to produce three numbers. A backend that keeps
    /// the library in memory should override this and count in place: the
    /// summary endpoint that asks is the one clients poll.
    fn counts(&self) -> LibraryCounts {
        let albums = self.get_albums();
        LibraryCounts {
            albums: albums.len(),
            artists: self.get_artists().len(),
            tracks: albums.iter().map(|album| album.tracks.lock().len()).sum(),
        }
    }

    /// Force an update of the library data in the underlying system
    ///
    /// This differs from refresh_library in that it asks the backend system
    /// to scan for new files or changes, rather than just refreshing our in-memory data.
    /// Returns true if the update was initiated successfully, false otherwise.
    fn force_update(&self) -> bool {
        // Default implementation does nothing and returns false
        false
    }

    /// Whether this library supports deleting albums and tracks from disk.
    /// Default is false; only backends with direct filesystem access should override.
    fn supports_delete(&self) -> bool {
        false
    }

    /// Delete an album and all its tracks from the underlying filesystem.
    /// A library refresh is triggered automatically on success.
    /// Returns Err if not supported or if deletion fails.
    fn delete_album(&self, album_id: &Identifier) -> Result<(), LibraryError> {
        let _ = album_id;
        Err(LibraryError::InternalError("Delete not supported by this library".to_string()))
    }

    /// Delete a single track by its URI (relative path like `Artist/Album/01.flac`).
    /// A library refresh is triggered automatically on success.
    /// Returns Err if not supported or if deletion fails.
    fn delete_track(&self, track_uri: &str) -> Result<(), LibraryError> {
        let _ = track_uri;
        Err(LibraryError::InternalError("Delete not supported by this library".to_string()))
    }

    /// Get all unique raw genres from album tags, sorted alphabetically (no cleanup applied)
    fn get_raw_album_genres(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut genres: Vec<String> = self.get_albums()
            .into_iter()
            .flat_map(|a| a.genres)
            .filter(|g| seen.insert(g.clone()))
            .collect();
        genres.sort_unstable();
        genres
    }

    /// The same, or why they cannot be read.
    fn list_album_genres(&self) -> Result<Vec<String>, LibraryError> {
        Ok(self.get_raw_album_genres())
    }

    /// Get all unique raw genres from artist metadata, sorted alphabetically (no cleanup applied)
    fn get_raw_artist_genres(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut genres: Vec<String> = self.get_artists()
            .into_iter()
            .filter_map(|a| a.metadata)
            .flat_map(|m| m.genres)
            .filter(|g| seen.insert(g.clone()))
            .collect();
        genres.sort_unstable();
        genres
    }

    /// Get all unique raw genres (albums + artist metadata combined), no cleanup applied
    fn get_raw_genres(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut genres: Vec<String> = self.get_raw_album_genres()
            .into_iter()
            .chain(self.get_raw_artist_genres())
            .filter(|g| seen.insert(g.clone()))
            .collect();
        genres.sort_unstable();
        genres
    }

    /// Get all unique genres from album tags, sorted alphabetically
    fn get_album_genres(&self) -> Vec<String> {
        crate::helpers::genre_cleanup::clean_genres_global(self.get_raw_album_genres())
    }

    /// Get all unique genres from artist metadata, sorted alphabetically
    fn get_artist_genres(&self) -> Vec<String> {
        crate::helpers::genre_cleanup::clean_genres_global(self.get_raw_artist_genres())
    }

    /// Get all unique genres from albums and artist metadata combined, sorted alphabetically
    fn get_genres(&self) -> Vec<String> {
        crate::helpers::genre_cleanup::clean_genres_global(self.get_raw_genres())
    }

    /// Get albums filtered by genre (case-insensitive, cleanup applied to album genres before matching)
    fn get_albums_by_genre(&self, genre: &str) -> Vec<Album> {
        let genre_lower = genre.to_lowercase();
        self.get_albums()
            .into_iter()
            .filter(|a| {
                let cleaned = crate::helpers::genre_cleanup::clean_genres_global(a.genres.clone());
                cleaned.iter().any(|g| g.to_lowercase() == genre_lower)
            })
            .collect()
    }

    /// Get artists filtered by genre via their metadata (case-insensitive, cleanup applied)
    fn get_artists_by_genre(&self, genre: &str) -> Vec<Artist> {
        let genre_lower = genre.to_lowercase();
        self.get_artists()
            .into_iter()
            .filter(|a| {
                a.metadata.as_ref()
                    .map(|m| {
                        let cleaned = crate::helpers::genre_cleanup::clean_genres_global(m.genres.clone());
                        cleaned.iter().any(|g| g.to_lowercase() == genre_lower)
                    })
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Get all unique categories (explicitly mapped genre labels) from albums and artist metadata
    ///
    /// Categories are only genres that have an explicit mapping configured.
    /// Genres without a mapping are excluded — use get_genres() for all cleaned genres.
    ///
    /// The answer is kept by the web server, so as with `list_albums` a failure
    /// must not pass for an empty list.
    fn get_categories(&self) -> Result<Vec<String>, LibraryError> {
        let artists = self.list_artists()?.into_iter().filter_map(|(artist, _)| artist.metadata);
        let genres: std::collections::BTreeSet<String> =
            self.list_album_genres()?.into_iter().chain(artists.flat_map(|meta| meta.genres)).collect();
        Ok(crate::helpers::genre_cleanup::map_to_categories_global(genres.into_iter().collect()))
    }

    /// Get albums filtered by category (case-insensitive, explicit mappings only).
    /// Checks both album-level genre tags and artist metadata genres.
    fn get_albums_by_category(&self, category: &str) -> Result<Vec<Album>, LibraryError> {
        let cat_lower = category.to_lowercase();

        // Build a set of artist names whose metadata genres include this category
        let artist_matches: std::collections::HashSet<String> = self.list_artists()?
            .into_iter()
            .filter(|(a, _)| {
                a.metadata.as_ref()
                    .map(|m| {
                        let cats = crate::helpers::genre_cleanup::map_to_categories_global(m.genres.clone());
                        cats.iter().any(|c| c.to_lowercase() == cat_lower)
                    })
                    .unwrap_or(false)
            })
            .map(|(a, _)| a.name.to_lowercase())
            .collect();

        Ok(self.list_albums()?
            .into_iter()
            .filter(|a| {
                // Check album-level genre tags first
                let cats = crate::helpers::genre_cleanup::map_to_categories_global(a.genres.clone());
                if cats.iter().any(|c| c.to_lowercase() == cat_lower) {
                    return true;
                }
                // Fall back to artist metadata genres
                let artists = a.artists.lock();
                artists.iter().any(|name| artist_matches.contains(&name.to_lowercase()))
            })
            .collect())
    }

    /// Get artists filtered by category via their metadata (case-insensitive, explicit mappings only)
    fn get_artists_by_category(&self, category: &str) -> Vec<Artist> {
        let cat_lower = category.to_lowercase();
        self.get_artists()
            .into_iter()
            .filter(|a| {
                a.metadata.as_ref()
                    .map(|m| {
                        let cats = crate::helpers::genre_cleanup::map_to_categories_global(m.genres.clone());
                        cats.iter().any(|c| c.to_lowercase() == cat_lower)
                    })
                    .unwrap_or(false)
            })
            .collect()
    }

    /// Allow downcasting to concrete types
    fn as_any(&self) -> &dyn std::any::Any;
    
    /// Get an image by identifier
    /// the identifier has no specific format, it can be used differently 
    /// depending on the library implementation
    /// returns a tuple of (image data, mime type)
    fn get_image(&self, identifier: String) -> Option<(Vec<u8>, String)>;

    /// Like `get_image`, but `Ok(None)` only if there certainly is no image.
    ///
    /// Clients may remember that. A server that is away or slow, or an album
    /// that is not known (yet), is an error, and so is any doubt.
    fn find_image(&self, identifier: String) -> Result<Option<(Vec<u8>, String)>, LibraryError> {
        match self.get_image(identifier) {
            Some(image) => Ok(Some(image)),
            None => Err(LibraryError::QueryError("no image found".to_string())),
        }
    }
    
    /// An opaque token that changes whenever this library's contents change.
    ///
    /// `None` means the backend does not track changes. Callers must then emit
    /// no validator: claiming one a backend cannot honour is worse than
    /// omitting it.
    fn library_version(&self) -> Option<String> {
        None
    }

    /// An opaque token naming the generation of this library's contents: it
    /// changes when the library is *reloaded*, and not when a merge changes
    /// what it holds.
    ///
    /// This is what an enrichment batch names and what a refusal compares, so
    /// the refusal means "the library was reloaded since you computed this
    /// batch" and nothing else. `None` means the backend cannot track reloads,
    /// and a caller must then name no generation in its batches — a backend
    /// reporting `None` refuses any batch that names one, since it cannot
    /// honour the claim.
    ///
    /// Distinct from [`Self::library_version`], which is the ETag validator on
    /// the list routes and moves on every change including a merge.
    fn library_generation(&self) -> Option<String> {
        None
    }

    /// This library as an enrichment sink, when it accepts enrichment results.
    ///
    /// `None` by default. It is a method rather than a downcast per backend so
    /// that `POST /api/library/<p>/enrichment` does not have to know which
    /// concrete libraries exist.
    fn as_enrichment_sink(&self) -> Option<&dyn EnrichmentSink> {
        None
    }

    /// Get a list of meta keys for the library
    /// 
    /// This method should return a list of meta keys that are available in the 
    /// library.
    /// The default implementation returns an empty vector.    
    fn get_meta_keys(&self) -> Vec<String> {
        vec![]
    }

    /// Get a specific metadata value as string
    /// 
    /// This method should return a specific metadata value for a given key.
    /// The default implementation returns None.
    fn get_metadata_value(&self, _key: &str) -> Option<String> {
        None
    }
    
    /// Get all metadata as a HashMap with JSON values
    /// 
    /// This method should return all metadata for the library as a HashMap with
    /// JSON values. The default implementation returns an empty HashMap.
    fn get_metadata(&self) -> Option<std::collections::HashMap<String, serde_json::Value>> {
        // Convert string metadata to JSON values
        let mut result = std::collections::HashMap::new();
        
        // Add each meta key to the result
        for key in self.get_meta_keys() {
            if let Some(value) = self.get_metadata_value(&key) {
                // Try to parse as JSON, fall back to string value
                match serde_json::from_str(&value) {
                    Ok(json_value) => {
                        result.insert(key, json_value);
                    },
                    Err(_) => {
                        // Use string value
                        result.insert(key, serde_json::Value::String(value));
                    }
                }
            }
        }
        
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use parking_lot::Mutex;

    /// A library that knows nothing except which albums belong to one artist.
    /// It exists to pin down the *default* `album_count_for_artist`, which is
    /// what every backend that does not keep an album-artist index inherits.
    struct CountingLibrary {
        albums: Vec<Album>,
        calls: Mutex<usize>,
    }

    fn album(id: u64) -> Album {
        Album {
            id: Identifier::Numeric(id),
            name: format!("Album {}", id),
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

    impl LibraryInterface for CountingLibrary {
        fn new() -> Self {
            CountingLibrary { albums: Vec::new(), calls: Mutex::new(0) }
        }
        fn is_loaded(&self) -> bool { true }
        fn refresh_library(&self) -> Result<(), LibraryError> { Ok(()) }
        fn get_albums(&self) -> Vec<Album> { self.albums.clone() }
        fn get_artists(&self) -> Vec<Artist> { Vec::new() }
        fn get_album_by_artist_and_name(&self, _artist: &str, _album: &str) -> Option<Album> { None }
        fn get_album_by_id(&self, _id: &Identifier) -> Option<Album> { None }
        fn get_artist_by_name(&self, _name: &str) -> Option<Artist> { None }
        fn get_albums_by_artist_id(&self, _artist_id: &Identifier) -> Vec<Album> {
            *self.calls.lock() += 1;
            self.albums.clone()
        }
        fn as_any(&self) -> &dyn std::any::Any { self }
        fn get_image(&self, _identifier: String) -> Option<(Vec<u8>, String)> { None }
    }

    /// A backend that does not override the method must keep the answer it gave
    /// before the method existed: the length of the album list for that artist.
    #[test]
    fn default_album_count_for_artist_falls_back_to_listing_the_albums() {
        let library = CountingLibrary {
            albums: vec![album(1), album(2), album(3)],
            calls: Mutex::new(0),
        };

        assert_eq!(library.album_count_for_artist(&Identifier::Numeric(7)), 3);
        assert_eq!(*library.calls.lock(), 1, "default should delegate exactly once");
    }

    #[test]
    fn default_album_count_for_artist_is_zero_without_albums() {
        let library = CountingLibrary { albums: Vec::new(), calls: Mutex::new(0) };

        assert_eq!(library.album_count_for_artist(&Identifier::Numeric(7)), 0);
    }

    /// The three maps a merge touches, indexed the way a load leaves them.
    fn maps(
        albums: Vec<Album>,
        artists: Vec<Artist>,
    ) -> (
        RwLock<HashMap<String, Album>>,
        RwLock<HashMap<String, Artist>>,
        RwLock<AlbumArtists>,
    ) {
        let mut mapping = AlbumArtists::new();
        for album in &albums {
            for name in album.artists.lock().iter() {
                let id = artists
                    .iter()
                    .find(|a| &a.name == name)
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| artist_id_for(name));
                mapping.add_mapping(album.id.clone(), id);
            }
        }
        (
            RwLock::new(albums.into_iter().map(|a| (a.name.clone(), a)).collect()),
            RwLock::new(artists.into_iter().map(|a| (a.name.clone(), a)).collect()),
            RwLock::new(mapping),
        )
    }

    fn artist(name: &str) -> Artist {
        Artist {
            id: Identifier::String(name.to_string()),
            name: name.to_string(),
            is_multi: false,
            metadata: None,
        }
    }

    /// A batch that repeats an entry must merge it once. The merge is by
    /// comparison against the map, and the map is written in place, so the
    /// second copy is compared against what the first one wrote.
    #[test]
    fn a_repeated_entry_in_one_batch_is_applied_once() {
        let (albums, artists, mapping) = maps(vec![album(1)], vec![]);
        let genres = acr_types::enrichment::AlbumGenres {
            id: "1".to_string(),
            genres: vec!["rock".to_string()],
        };
        let batch = EnrichmentBatch {
            library_generation: None,
            artists: vec![],
            albums: vec![genres.clone(), genres],
        };

        let (applied, changed) = apply_batch(&albums, &artists, &mapping, NewArtist::WithEmptyMetadata, &batch);

        assert_eq!(applied.albums, 1, "the same genres twice is one change");
        assert!(changed);
        assert_eq!(albums.read()["Album 1"].genres, vec!["rock"]);
    }

    /// Nothing to merge must not report a change: a caller that tracks a
    /// version bumps on this bool, and a bump invalidates every client's cache.
    #[test]
    fn a_batch_that_changes_nothing_reports_no_change() {
        let mut existing = album(1);
        existing.genres = vec!["rock".to_string()];
        let (albums, artists, mapping) = maps(vec![existing], vec![]);

        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![],
                albums: vec![acr_types::enrichment::AlbumGenres {
                    id: "1".to_string(),
                    genres: vec!["rock".to_string()],
                }],
            },
        );

        assert_eq!(applied.albums, 0);
        assert!(!changed);
    }

    /// An id no longer in the library is skipped rather than inserted: the
    /// batch was computed against a list this library may since have reloaded.
    #[test]
    fn an_entry_for_something_the_library_does_not_have_is_ignored() {
        let (albums, artists, mapping) = maps(vec![album(1)], vec![artist("Bowie")]);

        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Someone Else".to_string(),
                    mbid: vec!["x".to_string()],
                    ..Default::default()
                }],
                albums: vec![acr_types::enrichment::AlbumGenres {
                    id: "77".to_string(),
                    genres: vec!["rock".to_string()],
                }],
            },
        );

        assert_eq!((applied.albums, applied.artists), (0, 0));
        assert!(!changed);
        assert_eq!(artists.read().len(), 1, "nothing may be inserted");
    }

    /// `metadata` going from absent to present is visible in the JSON a client
    /// reads, so it counts as a change even when every field in it is empty.
    #[test]
    fn giving_an_artist_its_first_metadata_is_a_change() {
        let (albums, artists, mapping) = maps(vec![], vec![artist("Bowie")]);

        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Bowie".to_string(),
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        assert_eq!(applied.artists, 1);
        assert!(changed);
        assert!(artists.read()["Bowie"].metadata.is_some());
    }

    /// A name that covers several artists keeps no metadata at all. The
    /// lookup clears it — nothing it found describes a single artist — and the
    /// artist routes serve that as `"metadata": null`, which is what a client
    /// reads to tell "several artists" from "one artist, nothing known".
    #[test]
    fn a_cleared_multi_artist_keeps_no_metadata() {
        let mut existing = artist("Simon & Garfunkel");
        existing.metadata = Some(ArtistMeta::new());
        let (albums, artists, mapping) = maps(vec![], vec![existing]);

        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Simon & Garfunkel".to_string(),
                    is_multi: true,
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        assert_eq!(applied.artists, 1);
        assert!(changed);
        let artists = artists.read();
        assert!(artists["Simon & Garfunkel"].is_multi);
        assert!(
            artists["Simon & Garfunkel"].metadata.is_none(),
            "a cleared multi-artist serves null, not an empty object"
        );
    }

    /// Applying the same cleared multi-artist twice must not look like a
    /// second change: on MPD that would bump the version and invalidate every
    /// client's cached list for nothing.
    #[test]
    fn clearing_an_already_cleared_multi_artist_is_not_a_change() {
        let mut existing = artist("Simon & Garfunkel");
        existing.is_multi = true;
        let (albums, artists, mapping) = maps(vec![], vec![existing]);

        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Simon & Garfunkel".to_string(),
                    is_multi: true,
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        assert_eq!(applied.artists, 0);
        assert!(!changed);
    }

    /// A multi-artist a lookup did find something for keeps what it found:
    /// only the empty case means "cleared".
    #[test]
    fn a_multi_artist_with_something_to_say_keeps_its_metadata() {
        let (albums, artists, mapping) = maps(vec![], vec![artist("Simon & Garfunkel")]);

        apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Simon & Garfunkel".to_string(),
                    is_multi: true,
                    genres: vec!["folk".to_string()],
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        let artists = artists.read();
        let a = &artists["Simon & Garfunkel"];
        assert!(a.is_multi);
        assert_eq!(a.metadata.as_ref().unwrap().genres, vec!["folk"]);
    }

    /// A provider's own URL is stored exactly as it arrives: it is not the
    /// daemon's to rewrite, and the artist list route serves it verbatim.
    #[test]
    fn an_external_thumbnail_url_is_carried_unchanged() {
        let (albums, artists, mapping) = maps(vec![], vec![artist("Bowie")]);

        apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Bowie".to_string(),
                    thumb_url: vec![
                        "/api/coverart/artist/YWJj/image".to_string(),
                        "https://example.com/artist.png".to_string(),
                    ],
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        let artists = artists.read();
        assert_eq!(
            artists["Bowie"].metadata.as_ref().unwrap().thumb_url,
            vec![
                "/api/coverart/artist/YWJj/image".to_string(),
                "https://example.com/artist.png".to_string(),
            ]
        );
    }

    /// The detail fields a batch carries are merged, and their arrival counts
    /// as a change.
    ///
    /// This is the whole replacement for `LibraryEnricher::artist_detail`: the
    /// artist routes serve what is merged here, so a batch that carried these
    /// and a merge that dropped them would leave those routes permanently
    /// without a biography — with every route test still green, because those
    /// build their own fixtures. And it has to *count*: an unnoticed change
    /// does not bump `library_version`, so every client's cached list stays
    /// valid and nobody ever refetches the artist.
    #[test]
    fn the_artist_detail_fields_a_batch_carries_are_merged_and_counted() {
        let (albums, artists, mapping) = maps(vec![], vec![artist("Bowie")]);

        let batch = |bio: Option<&str>| EnrichmentBatch {
            library_generation: None,
            artists: vec![acr_types::enrichment::ArtistSummary {
                name: "Bowie".to_string(),
                biography: bio.map(ToOwned::to_owned),
                biography_source: bio.map(|_| "LastFM".to_string()),
                banner_url: vec!["https://example.com/banner.png".to_string()],
                ..Default::default()
            }],
            albums: vec![],
        };

        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &batch(Some("Born in Brixton.")),
        );
        assert_eq!(applied.artists, 1);
        assert!(changed);
        {
            let held = artists.read();
            let meta = held["Bowie"].metadata.as_ref().unwrap();
            assert_eq!(meta.biography.as_deref(), Some("Born in Brixton."));
            assert_eq!(meta.biography_source.as_deref(), Some("LastFM"));
            assert_eq!(meta.banner_url, vec!["https://example.com/banner.png"]);
        }

        // The same batch again is not news, and must not bump the version.
        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &batch(Some("Born in Brixton.")),
        );
        assert_eq!(applied.artists, 0);
        assert!(!changed, "an identical batch says nothing new");

        // A different biography is.
        let (applied, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &batch(Some("Born in Brixton, 1947.")),
        );
        assert_eq!(applied.artists, 1);
        assert!(changed);
    }

    /// A summary that is genuinely empty apart from `is_multi` still clears the
    /// artist's metadata, and the detail fields have to be part of what "empty"
    /// means or a summary carrying only a biography is read as empty and has it
    /// dropped.
    #[test]
    fn a_multi_artist_summary_carrying_only_a_biography_is_not_treated_as_empty() {
        let (albums, artists, mapping) = maps(vec![], vec![artist("Bowie")]);

        apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Bowie".to_string(),
                    is_multi: true,
                    biography: Some("Two people, as it turns out.".to_string()),
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        let held = artists.read();
        let meta = held["Bowie"]
            .metadata
            .as_ref()
            .expect("a summary that says something keeps its metadata");
        assert_eq!(meta.biography.as_deref(), Some("Two people, as it turns out."));
    }

    /// An empty genre list never clears what a library already read from tags:
    /// the tags are better data than a lookup that found nothing.
    #[test]
    fn an_empty_genre_list_does_not_clear_existing_genres() {
        let mut existing = album(1);
        existing.genres = vec!["jazz".to_string()];
        let (albums, artists, mapping) = maps(vec![existing], vec![]);

        let (_, changed) = apply_batch(
            &albums,
            &artists,
            &mapping,
            NewArtist::WithEmptyMetadata,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![],
                albums: vec![acr_types::enrichment::AlbumGenres {
                    id: "1".to_string(),
                    genres: vec![],
                }],
            },
        );

        assert!(!changed);
        assert_eq!(albums.read()["Album 1"].genres, vec!["jazz"]);
    }

    #[test]
    fn a_backend_that_does_not_opt_in_reports_no_version() {
        // The mock in this module does not override library_version.
        let lib = CountingLibrary::new();
        assert_eq!(lib.library_version(), None);
    }

    /// `apply_batch`'s album lookup must stay near-constant per entry: on a
    /// realistically large library, a per-entry `values_mut().find(...)`
    /// scan turns a handful of batch entries into hundreds of thousands of
    /// allocating string comparisons under the write lock. This runs the
    /// same shape a real sweep does (a large library, a batch that touches a
    /// scattered handful of it, repeated many times) and bounds the total
    /// time generously: an id-indexed lookup finishes this in well under a
    /// second even in an unoptimised test build, while a reintroduced
    /// per-entry scan does not.
    ///
    /// The bound is wall-clock, so the margins are worth recording. On an idle
    /// machine this finishes in about 0.4 s, and with every core saturated in
    /// about 0.6 s, against the 2 s bound; a reintroduced per-entry scan takes
    /// about 4 s. If it ever fails on a loaded build host, raising the bound is
    /// the wrong fix -- 2 s is only half the regression it exists to catch, so
    /// a higher bound stops catching it. Replace it with something
    /// scale-invariant instead: the ratio between two library sizes, or a
    /// direct count of comparisons, neither of which depends on how busy the
    /// machine is.
    #[test]
    fn apply_batch_stays_fast_against_a_large_library() {
        const ALBUM_COUNT: u64 = 20_000;
        const BATCH_SIZE: u64 = 50;
        const SWEEPS: u64 = 50;

        let all_albums: Vec<Album> = (0..ALBUM_COUNT).map(album).collect();
        let (albums, artists, mapping) = maps(all_albums, vec![]);

        let start = std::time::Instant::now();
        for sweep in 0..SWEEPS {
            let batch = EnrichmentBatch {
                library_generation: None,
                artists: vec![],
                albums: (0..BATCH_SIZE)
                    .map(|i| {
                        // Spread the touched ids across the whole library
                        // rather than clustering them, so an id-based index
                        // is the only thing that can keep this fast.
                        let id = (sweep * 977 + i * 4001) % ALBUM_COUNT;
                        acr_types::enrichment::AlbumGenres {
                            id: id.to_string(),
                            genres: vec![format!("genre-{sweep}-{i}")],
                        }
                    })
                    .collect(),
            };
            apply_batch(&albums, &artists, &mapping, NewArtist::WithEmptyMetadata, &batch);
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "apply_batch took {elapsed:?} for {SWEEPS} batches of {BATCH_SIZE} \
             against a {ALBUM_COUNT}-album library; a per-entry linear scan \
             is the likely cause if this regresses",
        );
    }

    #[test]
    fn a_new_version_starts_at_zero() {
        assert_eq!(LibraryVersion::new().get(), 0);
    }

    #[test]
    fn bumping_increases_the_version() {
        let v = LibraryVersion::new();
        v.bump();
        assert_eq!(v.get(), 1);
        v.bump();
        assert_eq!(v.get(), 2);
    }

    #[test]
    fn clones_share_one_counter() {
        // The updaters hold clones; a bump through one must be visible through
        // the library's own handle, or the ETag would not move.
        let v = LibraryVersion::new();
        let handed_to_an_updater = v.clone();
        handed_to_an_updater.bump();
        assert_eq!(v.get(), 1);
    }

    #[test]
    fn the_token_combines_the_nonce_and_the_counter() {
        let v = LibraryVersion::new();
        let first = v.token();
        v.bump();
        let second = v.token();

        assert_ne!(first, second, "a bump must change the token");
        let (nonce_a, count_a) = first.rsplit_once('-').unwrap();
        let (nonce_b, count_b) = second.rsplit_once('-').unwrap();
        assert_eq!(nonce_a, nonce_b, "the nonce is stable within one counter");
        assert_eq!(count_a, "0");
        assert_eq!(count_b, "1");
    }

    #[test]
    fn two_counters_never_share_a_nonce() {
        // This is the property that makes a restart safe: a fresh counter must
        // not reissue a token an earlier one already handed out.
        let a = LibraryVersion::new();
        let b = LibraryVersion::new();
        assert_ne!(a.token(), b.token(), "a new counter must not reuse a token");
    }

    #[test]
    fn a_clone_reports_the_same_token() {
        let v = LibraryVersion::new();
        let handed_out = v.clone();
        handed_out.bump();
        assert_eq!(v.token(), handed_out.token());
    }

    /// The two counters answer different questions, so they move
    /// independently: a change to the contents is not a reload, and a reload
    /// is not (only) a change. Neither token can be mistaken for the other's.
    #[test]
    fn the_generation_and_the_version_move_independently() {
        let v = LibraryVersion::new();
        let (version, generation) = (v.token(), v.generation_token());

        v.bump();
        assert_ne!(v.token(), version, "a change moves the version");
        assert_eq!(
            v.generation_token(),
            generation,
            "but a change is not a reload"
        );

        v.bump_generation();
        assert_ne!(v.generation_token(), generation, "a reload moves it");
        assert_ne!(
            v.generation_token(),
            v.token(),
            "and no generation token can be read as a version token"
        );
    }

    /// The updaters and the API hold clones, so a reload seen through one
    /// handle has to be seen through all of them — exactly as a bump is.
    #[test]
    fn clones_share_one_generation() {
        let v = LibraryVersion::new();
        let handed_out = v.clone();
        handed_out.bump_generation();
        assert_eq!(v.generation_token(), handed_out.generation_token());
    }

    /// Two libraries in one process, or one library across a restart, must not
    /// report the same generation: a caller holding one from before must be
    /// refused rather than have its batch merged into a different library.
    #[test]
    fn two_counters_never_share_a_generation() {
        let a = LibraryVersion::new();
        let b = LibraryVersion::new();
        assert_ne!(a.generation_token(), b.generation_token());
    }

    #[test]
    fn a_backend_that_does_not_opt_in_reports_no_generation() {
        let lib = CountingLibrary::new();
        assert_eq!(lib.library_generation(), None);
        assert!(
            lib.as_enrichment_sink().is_none(),
            "and accepts no enrichment"
        );
    }

    //
    // Artist splits corrected by the batch
    //

    /// One album, indexed exactly as a load leaves it: its artist list is the
    /// plain separator split of `album_artist`, an `Artist` exists for each
    /// part, the album-artist mapping names them, and `artists_flat` holds the
    /// string that was split.
    ///
    /// The split comes from `audiocontrol::resolver::split_album_artist` rather
    /// than being written out by hand: these tests are about correcting what
    /// that function produces, so a fixture that guessed differently would
    /// stop testing the case it names.
    fn library_with_album_artist(
        album_artist: &str,
    ) -> (
        RwLock<HashMap<String, Album>>,
        RwLock<HashMap<String, Artist>>,
        RwLock<AlbumArtists>,
    ) {
        let parts = crate::audiocontrol::resolver::split_album_artist(album_artist, None)
            .unwrap_or_else(|| vec![album_artist.to_string()]);
        let mut first = album(1);
        first.artists = Arc::new(parking_lot::Mutex::new(parts.clone()));
        first.artists_flat = Some(album_artist.to_string());
        maps(vec![first], parts.iter().map(|p| artist(p)).collect())
    }

    fn artists_of_album(albums: &RwLock<HashMap<String, Album>>) -> Vec<String> {
        albums.read()["Album 1"].artists.lock().clone()
    }

    /// A batch whose only content is a claim about how one name splits.
    fn split_claim(name: &str, into: &[&str]) -> EnrichmentBatch {
        EnrichmentBatch {
            library_generation: None,
            artists: vec![acr_types::enrichment::ArtistSummary {
                name: name.to_string(),
                split_into: Some(into.iter().map(|s| s.to_string()).collect()),
                ..Default::default()
            }],
            albums: vec![],
        }
    }

    fn merge(
        albums: &RwLock<HashMap<String, Album>>,
        artists: &RwLock<HashMap<String, Artist>>,
        mapping: &RwLock<AlbumArtists>,
        batch: &EnrichmentBatch,
    ) -> (Applied, bool) {
        apply_batch(albums, artists, mapping, NewArtist::WithEmptyMetadata, batch)
    }

    /// The easy direction: the loader kept a name whole because it holds no
    /// separator, and the batch says it is two artists.
    #[test]
    fn a_batch_can_split_a_name_the_loader_kept_whole() {
        let (albums, artists, mapping) = library_with_album_artist("Alpha and Beta");
        assert_eq!(
            artists_of_album(&albums),
            vec!["Alpha and Beta"],
            "' and ' is not a separator, so the load leaves this whole"
        );

        let (applied, changed) = merge(
            &albums,
            &artists,
            &mapping,
            &split_claim("Alpha and Beta", &["Alpha", "Beta"]),
        );

        assert_eq!(artists_of_album(&albums), vec!["Alpha", "Beta"]);
        assert!(changed, "a rewritten artist list is a change a client sees");
        assert_eq!(applied.albums, 1);

        let held = artists.read();
        assert!(held.contains_key("Alpha") && held.contains_key("Beta"));
        assert!(
            !held.contains_key("Alpha and Beta"),
            "the name no album refers to any more must not stay in the artist list"
        );

        let mapping = mapping.read();
        assert_eq!(mapping.count_albums_for_artist(&held["Alpha"].id), 1);
        assert_eq!(mapping.count_albums_for_artist(&held["Beta"].id), 1);
        assert_eq!(
            mapping.count_albums_for_artist(&Identifier::String("Alpha and Beta".to_string())),
            0,
            "and the mapping must not still attribute the album to it"
        );
    }

    /// The harder direction, and the one a separator-only split gets wrong by
    /// construction: "Emerson, Lake & Palmer" is one artist and the plain split
    /// makes three. `Some` of one element is what says so, and it is why that is
    /// not the same answer as `None`.
    #[test]
    fn a_batch_can_rejoin_a_name_the_loader_split() {
        let (albums, artists, mapping) = library_with_album_artist("Emerson, Lake & Palmer");
        assert_eq!(
            artists_of_album(&albums),
            vec!["Emerson", "Lake", "Palmer"],
            "the plain split makes three artists out of one"
        );

        let (applied, changed) = merge(
            &albums,
            &artists,
            &mapping,
            &split_claim("Emerson, Lake & Palmer", &["Emerson, Lake & Palmer"]),
        );

        assert_eq!(artists_of_album(&albums), vec!["Emerson, Lake & Palmer"]);
        assert!(changed);
        assert_eq!(applied.albums, 1);

        let held = artists.read();
        assert_eq!(
            held.keys().collect::<Vec<_>>(),
            vec!["Emerson, Lake & Palmer"],
            "the three the split invented are gone and the real one is there"
        );

        let mapping = mapping.read();
        assert_eq!(
            mapping.count_albums_for_artist(&held["Emerson, Lake & Palmer"].id),
            1
        );
        for phantom in ["Emerson", "Lake", "Palmer"] {
            assert_eq!(
                mapping.count_albums_for_artist(&Identifier::String(phantom.to_string())),
                0,
                "{} must no longer be attributed the album",
                phantom
            );
        }
    }

    /// The rejoin's own metadata lands in the same batch. This is the ordering
    /// inside `apply_batch` -- splits before the per-artist merge -- and without
    /// it the artist the rejoin creates would wait a whole sweep for the MBID
    /// and genres the very same summary already carried.
    #[test]
    fn a_rejoined_artist_keeps_the_metadata_its_own_summary_carried() {
        let (albums, artists, mapping) = library_with_album_artist("Emerson, Lake & Palmer");

        merge(
            &albums,
            &artists,
            &mapping,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Emerson, Lake & Palmer".to_string(),
                    mbid: vec!["elp-mbid".to_string()],
                    genres: vec!["progressive rock".to_string()],
                    split_into: Some(vec!["Emerson, Lake & Palmer".to_string()]),
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        let artists = artists.read();
        let meta = artists["Emerson, Lake & Palmer"]
            .metadata
            .as_ref()
            .expect("the rejoined artist carries metadata");
        assert_eq!(meta.mbid, vec!["elp-mbid"]);
        assert_eq!(meta.genres, vec!["progressive rock"]);
    }

    /// `None` makes no claim, and a summary full of metadata is still no claim.
    /// This is what keeps a metadata sweep from rewriting artist lists it was
    /// never asked about -- and what a peer that predates the field sends.
    #[test]
    fn a_summary_making_no_split_claim_leaves_the_artist_list_alone() {
        let (albums, artists, mapping) = library_with_album_artist("Emerson, Lake & Palmer");

        let (applied, changed) = merge(
            &albums,
            &artists,
            &mapping,
            &EnrichmentBatch {
                library_generation: None,
                artists: vec![acr_types::enrichment::ArtistSummary {
                    name: "Emerson, Lake & Palmer".to_string(),
                    mbid: vec!["elp-mbid".to_string()],
                    split_into: None,
                    ..Default::default()
                }],
                albums: vec![],
            },
        );

        assert_eq!(
            artists_of_album(&albums),
            vec!["Emerson", "Lake", "Palmer"],
            "the loader's answer stands where the batch makes no claim"
        );
        assert_eq!(applied.albums, 0);
        assert!(
            !changed,
            "and a summary naming an artist this library does not hold changes nothing"
        );
    }

    /// A claim the library already satisfies is not a change. A backend bumps
    /// its version on this bool, so a claim that arrives on every sweep -- and
    /// it does, because the album keeps the string it was split from -- must not
    /// invalidate every client's cached list once per sweep, for ever.
    #[test]
    fn a_split_already_applied_is_not_a_change() {
        let (albums, artists, mapping) = library_with_album_artist("Alpha and Beta");
        let claim = split_claim("Alpha and Beta", &["Alpha", "Beta"]);

        let (_, first) = merge(&albums, &artists, &mapping, &claim);
        let (applied, second) = merge(&albums, &artists, &mapping, &claim);

        assert!(first, "the first application changes the list");
        assert!(!second, "the second finds nothing left to do");
        assert_eq!((applied.albums, applied.artists), (0, 0));
        assert_eq!(artists_of_album(&albums), vec!["Alpha", "Beta"]);
    }

    /// A claim names an album-artist *string*, and only albums recorded under
    /// that string are rewritten. An album that happens to share one of the
    /// artists is not one of them.
    #[test]
    fn a_split_claim_only_reaches_the_albums_recorded_under_that_name() {
        let mut other = album(2);
        other.artists = Arc::new(parking_lot::Mutex::new(vec!["Alpha and Beta".to_string()]));
        other.artists_flat = Some("Alpha and Beta, Gamma".to_string());
        let mut named = album(1);
        named.artists = Arc::new(parking_lot::Mutex::new(vec!["Alpha and Beta".to_string()]));
        named.artists_flat = Some("Alpha and Beta".to_string());
        let (albums, artists, mapping) =
            maps(vec![named, other], vec![artist("Alpha and Beta")]);

        merge(
            &albums,
            &artists,
            &mapping,
            &split_claim("Alpha and Beta", &["Alpha", "Beta"]),
        );

        assert_eq!(artists_of_album(&albums), vec!["Alpha", "Beta"]);
        assert_eq!(
            albums.read()["Album 2"].artists.lock().clone(),
            vec!["Alpha and Beta"],
            "an album recorded under a different string keeps what the loader gave it"
        );
        assert!(
            artists.read().contains_key("Alpha and Beta"),
            "and the name is still an artist, because album 2 still refers to it"
        );
    }

    /// An album that recorded no album-artist string is not something a claim
    /// can name, whatever the batch says. Nothing but the two loaders records
    /// one, and a library built some other way keeps what it has.
    #[test]
    fn an_album_with_no_recorded_album_artist_is_never_rewritten() {
        let mut bare = album(1);
        bare.artists = Arc::new(parking_lot::Mutex::new(vec!["Alpha and Beta".to_string()]));
        bare.artists_flat = None;
        // Carrying metadata already, so that the per-artist merge below has
        // nothing to report either: `changed` then says only what the split did.
        let mut held = artist("Alpha and Beta");
        held.metadata = Some(ArtistMeta::new());
        let (albums, artists, mapping) = maps(vec![bare], vec![held]);

        let (applied, changed) = merge(
            &albums,
            &artists,
            &mapping,
            &split_claim("Alpha and Beta", &["Alpha", "Beta"]),
        );

        assert_eq!(artists_of_album(&albums), vec!["Alpha and Beta"]);
        assert_eq!(applied.albums, 0);
        assert!(!changed);
    }

    /// The one thing the two backends have never agreed on. An artist a split
    /// creates has to look like one the same backend's load creates: MPD serves
    /// `"metadata": {}` for an album artist nothing is known about, LMS serves
    /// `"metadata": null`. Getting this wrong changes a route's output for every
    /// artist a split ever produces.
    #[test]
    fn a_created_artist_follows_the_backends_own_convention() {
        for (policy, expected_metadata) in [
            (NewArtist::WithEmptyMetadata, true),
            (NewArtist::WithoutMetadata, false),
        ] {
            let (albums, artists, mapping) = library_with_album_artist("Alpha and Beta");
            apply_batch(
                &albums,
                &artists,
                &mapping,
                policy,
                &split_claim("Alpha and Beta", &["Alpha", "Beta"]),
            );
            assert_eq!(
                artists.read()["Alpha"].metadata.is_some(),
                expected_metadata,
                "{:?} decides whether a created artist carries an empty ArtistMeta",
                policy
            );
        }
    }

    /// **The two-phase apply, proved rather than asserted in a comment.**
    ///
    /// `apply_splits` must not hold the album map while it writes the artist map
    /// and the album-artist mapping. With `parking_lot`'s task-fair `RwLock` a
    /// queued album-map writer blocks new readers, so a merge holding
    /// `albums` read and waiting for `album_artists` write, a reload waiting for
    /// `albums` write, and `get_albums_by_artist_id` holding `album_artists`
    /// read and waiting for `albums` read close a permanent cycle. `parking_lot`
    /// has no timeout.
    ///
    /// The probe stops the merge exactly where phase two writes -- by holding the
    /// album's own artist-list mutex, which is the one lock phase two takes that
    /// is not one of the three maps -- and then asks whether the album map is
    /// free. It is, with two phases. It is not, with one. No wall-clock is
    /// involved and nothing hangs: the wait is a bounded spin on an observable
    /// (`artists` being held by somebody else), and exhausting it is a failure
    /// with its own message.
    #[test]
    fn a_merge_does_not_hold_the_album_map_while_it_writes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (albums, artists, mapping) = library_with_album_artist("Alpha and Beta");
        let claim = split_claim("Alpha and Beta", &["Alpha", "Beta"]);

        // The album's own list, taken out from under the map's lock so that
        // holding it does not hold the map.
        let target = albums.read()["Album 1"].artists.clone();
        let blocking = target.lock();

        let finished = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                merge(&albums, &artists, &mapping, &claim);
                finished.store(true, Ordering::SeqCst);
            });

            // Wait until the merge has taken the artist map. It cannot reach
            // the album list mutex above without it, in either the two-phase or
            // the one-phase shape, so this is the rendezvous both share.
            let mut reached = false;
            for _ in 0..2_000_000 {
                if artists.try_write().is_none() {
                    reached = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(
                reached,
                "the merge never took the artist map; the probe cannot say anything"
            );

            assert!(
                albums.try_write().is_some(),
                "the merge is writing while still holding the album map: that is the \
                 three-thread deadlock in the lock-order note, and a library reload \
                 plus one get_albums_by_artist_id would close it for good"
            );

            // Moves the guard into the closure, so a failed assertion above
            // releases it while unwinding. `thread::scope` joins the spawned
            // thread before the unwind resumes, and in the one-phase shape that
            // thread is blocked on this very mutex -- so taking `blocking` by
            // reference here instead would turn this test from one that fails
            // into one that hangs `cargo test`. That is the difference between
            // a guard someone fixes and a guard someone deletes.
            drop(blocking);
        });

        assert!(finished.load(Ordering::SeqCst));
        assert_eq!(
            artists_of_album(&albums),
            vec!["Alpha", "Beta"],
            "and the split still happened"
        );
    }

    /// A malformed claim is refused whole, not applied in part. The batch is a
    /// route a client can call, and each name in a claim becomes an entry in the
    /// artist list: half-applying `["", "  ", "Simon"]` leaves two blank-named
    /// artists behind and drops the artist that was there.
    #[test]
    fn a_claim_naming_an_empty_artist_is_refused_whole() {
        let (albums, artists, mapping) = library_with_album_artist("Emerson, Lake & Palmer");

        let (applied, changed) = merge(
            &albums,
            &artists,
            &mapping,
            &split_claim("Emerson, Lake & Palmer", &["", "  ", "Simon"]),
        );

        assert_eq!(
            artists_of_album(&albums),
            vec!["Emerson", "Lake", "Palmer"],
            "the loader's own split stands, which is what no claim already means"
        );
        assert_eq!((applied.albums, applied.artists), (0, 0));
        assert!(!changed);
        let held = artists.read();
        assert!(
            !held.contains_key("") && !held.contains_key("  ") && !held.contains_key("Simon"),
            "and nothing from the claim reached the artist list: {:?}",
            held.keys().collect::<Vec<_>>()
        );
    }

    /// The other two refusals, and the one normalisation that is silent.
    #[test]
    fn a_claim_is_bounded_in_length_and_count_and_deduplicated() {
        assert_eq!(
            normalise_claim("x", &["Simon".to_string(), " Simon ".to_string()]),
            Some(vec!["Simon".to_string()]),
            "trimmed, and a name repeated is not information: an album cannot list one twice"
        );
        assert_eq!(
            normalise_claim("x", &["A".repeat(MAX_SPLIT_NAME_BYTES + 1)]),
            None,
            "a name longer than any real one is a malformed batch, not a long artist"
        );
        assert_eq!(
            normalise_claim("x", &vec!["A".to_string(); MAX_SPLIT_PARTS + 1]),
            None,
            "and so is a claim naming more artists than a name can split into"
        );
        assert_eq!(
            normalise_claim("x", &vec!["A".to_string(); MAX_SPLIT_PARTS]),
            Some(vec!["A".to_string()]),
            "the bound itself is allowed"
        );
    }
}
