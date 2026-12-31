# WebSocket API

The Audiocontrol provides a WebSocket interface for real-time updates about player state, playback, and other events. This allows clients to maintain synchronized state without constant polling.

## Connection

Connect to the WebSocket endpoint at:

```
ws://<host>:<port>/api/events
```

Where:
- `<host>` is the address of the Audiocontrol server
- `<port>` is the port number (default is 1080)

> **On a HiFiBerryOS device, clients do not connect to port 1080.** nginx fronts
> the device on port 80 and proxies `/api/audiocontrol/` to `127.0.0.1:1080/api/`,
> so the WebSocket URL a client uses is `ws://<device>/api/audiocontrol/events`.
> The port 1080 form above is for direct access when testing against audiocontrol
> on its own.

## Message Format

All messages are JSON-formatted and follow these conventions:

### From Client to Server

#### Subscription Message

When a client connects to the WebSocket, it should send a subscription message to specify which events it wants to receive:

```json
{
  "players": ["mpd", "spotify"],  // Array of player IDs to subscribe to, or null for all players
  "event_types": ["state_changed", "song_changed"]  // Array of event types to subscribe to
}
```

Parameters:
- `players`: (Optional) Array of player IDs to subscribe to. Use `null` to subscribe to all players including the active player.
- `event_types`: (Optional) Array of event types to subscribe to. If omitted, subscribes to all events.

### From Server to Client

#### Welcome Message

When a client first connects:

```json
{
  "type": "welcome",
  "message": "Connected to AudioControl WebSocket API"
}
```

#### Subscription Confirmation

After a subscription request is processed:

```json
{
  "type": "subscription_updated",
  "message": "Subscription updated"
}
```

#### Event Messages

Event messages follow this general format:

```json
{
  "type": "event_type",
  "player_name": "mpd",
  "player_id": "mpd:6600",
  "source": {
    "player_name": "mpd",
    "player_id": "mpd:6600"
  }
  // Additional fields specific to the event type
}
```

`player_name` and `player_id` appear both at the top level and inside `source`.

> **Known issue.** The `player_id` inside `source` is currently built by appending
> the hardcoded MPD port `6600` to the player name, so it is wrong for every player
> other than MPD. The top-level `player_id`, which comes from the event's own
> source, is correct. **Clients should read the top-level `player_id` and ignore
> `source.player_id`.** For `volume_changed`, which has no player source at all,
> `source` degrades to `{"player_name": null, "player_id": "system:6600"}`.

`source` contains only `player_name` and `player_id`. It has no `is_active` field.

## Event Types

The authoritative list is `convert_to_websocket_message` in `src/api/events.rs`.
Every event below carries the common `player_name`, `player_id` and `source`
fields documented above; only the event-specific fields are shown.

### `state_changed`

Sent when player state changes.

```json
{
  "type": "state_changed",
  "state": "playing"
}
```

`state` is the string form of `PlaybackState`.

### `song_changed`

Sent when the current song changes. `song` may be `null` when playback stops with
no track loaded.

```json
{
  "type": "song_changed",
  "song": {
    "title": "Song Title",
    "artist": "Artist Name",
    "album": "Album Name",
    "duration": 180,
    "uri": "spotify:track:1234567890",
    "cover_art_url": "/api/library/mpd/image/..."
  }
}
```

### `song_information_update`

Sent when information about the *current* song is enriched after the fact — cover
art resolved, metadata looked up.

```json
{
  "type": "song_information_update",
  "song": { "title": "Song Title", "artist": "Artist Name", "cover_art_url": "..." }
}
```

**This is a partial update.** `title` and `artist` are present only so a client can
confirm the update still applies to the song it is showing; they are not themselves
updated. Every other field is optional, and an absent field means **unchanged** — it
does not mean "cleared". A client that overwrites its current song wholesale with
this payload will blank out fields that were previously populated.

From 0.16.0 `cover_art_url` for a radio stream can be superseded shortly after
the `song_changed` that introduced it. A stream carries no artwork for the track
itself, so the MPD backend fills the field with the station's logo straight away
— a client always has something to show — and marks it by setting
`song.metadata.cover_art_source` to `"station_logo"`. When a lookup then finds
the track's real album art, a `song_information_update` carries the better image
and resets `cover_art_source` to the provider that supplied it. Before 0.16.0 the
logo was the final answer and no marker was sent.

A client that treats the first `cover_art_url` it sees as final will keep showing
the station logo; one that applies partial updates as documented above needs no
change. Artwork that arrives with the song is never marked, and is never
replaced.

#### `song.metadata.cover_art_source`

The field says where `cover_art_url` came from, and it appears on both
`song_changed` and `song_information_update`. It is a plain string with a
closed set of values today, but treat it as open: a client must not assume it
knows every value it will meet, because the daemon ships separately from the
WebUI and the set grows.

| Value | Meaning |
|---|---|
| *absent* | The artwork arrived with the song, from the player itself. It is the track's own artwork and nothing will replace it. This is the case for local files, AirPlay senders and anything else that carries its own image. |
| `"station_logo"` | The artwork is only the radio station's logo, not artwork for the track being played. It is a placeholder shown so the client has something immediately, and a later `song_information_update` may replace it. **From 0.16.0.** |
| `"lastfm"` | Album art Last.fm supplied for the track. A real answer for the track, so nothing replaces it. **From 0.16.0.** |
| `"enrichment"` | Artwork that reached the song through a lookup which did not name itself. Like `"lastfm"`, a real answer for the track and not a placeholder. **New in 0.18.0.** |
| *a configured name* | Artwork from an endpoint configured under `services.external_coverart` — the value is that endpoint's `name`. A real answer for the track, so nothing replaces it. These lookups can take tens of seconds, so the update arrives well after `song_changed`. **New in 0.19.0.** |

The only distinction a client needs is placeholder versus real artwork, and
the rule for that is: `"station_logo"` is a placeholder, **everything else —
absent, `"enrichment"`, `"lastfm"`, or a value added after this was written —
is the track's own artwork**. A client that instead enumerates the values it
knows and treats an unrecognised one as a placeholder will re-flash artwork
that was already correct as soon as a new value ships.

From 0.19.0 an installation can configure its own cover art endpoints, whose
names appear here verbatim — so the set of values genuinely is open-ended, not
merely "open in principle". A client must not enumerate it. See
[external cover art providers](external-coverart.md).

`"enrichment"` in particular is what a pre-0.18.0 client meets first: it is the
value written when a lookup replaces a station logo without naming its own
source, where previously the logo's own `"station_logo"` marker was left
standing over the new image. A client that read that marker literally kept
showing the good artwork as a stand-in and let the next lookup overwrite it.

An update can also arrive after the `song_changed` for the *next* song, since
the lookup behind it is a network round trip and a radio track may be short.
That is what `title` and `artist` are on the payload for: compare them against
the song being shown and drop an update that no longer matches.

REST and the WebSocket now agree: the lookup behind this event writes the
better image into the player's stored song, so `GET /api/now-playing` reports
it too, and a client that reconnects and re-fetches now-playing gets the same
artwork a WebSocket subscriber already has, not the station logo. A client
that only polls will see `cover_art_url` change between two polls of the same
song, once the lookup completes.

`song.cover_art_url` and `song.metadata.lyrics_url` carry the externally
visible prefix when the connection was upgraded through a proxy that reports
`X-Forwarded-Prefix`. Before 0.15.0 these two fields carried the internal path
on the WebSocket while the REST `now-playing` response carried the external
one; a client that compensated for that difference by adding the prefix itself
should check for it first, as the shipped clients already do.

### `position_changed`

Sent periodically as playback position advances.

```json
{
  "type": "position_changed",
  "position": 45.5
}
```

`position` is a number — seconds, as a float. It is never an object. Duration is
not included; take it from the current song.

### `loop_mode_changed`

```json
{
  "type": "loop_mode_changed",
  "mode": "song"
}
```

`mode` is one of `"no"`, `"song"`, `"playlist"` — the `Display` form of `LoopMode`.
Note these are not the enum's Rust variant names (`None`, `Track`, `Playlist`), and
the field is `mode`, not `loop_mode`.

### `shuffle_changed`

Sent when shuffle mode changes.

```json
{
  "type": "shuffle_changed",
  "shuffle": true,
  "enabled": true
}
```

`shuffle` is the canonical field. `enabled` carries the same value and is emitted
only for compatibility with clients written before the rename described below; new
clients should read `shuffle` and treat `enabled` as deprecated.

> **Renamed.** This event was previously emitted as `random_changed`. The name was
> inconsistent with the rest of the API, where the capability is `shuffle` and the
> inbound update event is `shuffle_changed` — and because the server filters
> subscriptions by event name, a client subscribing to `shuffle_changed` (as the
> WebUI did) never received it. The subscription filter still accepts
> `random_changed`, so clients that subscribed to the old name keep working.

### `capabilities_changed`

```json
{
  "type": "capabilities_changed",
  "capabilities": ["play", "pause", "stop", "next", "previous", "seek", "shuffle", "loop", "queue"]
}
```

### `queue_changed`

Sent when the queue contents change. Carries no payload beyond the common fields —
clients must re-fetch `/api/player/<player-name>/queue`.

```json
{
  "type": "queue_changed"
}
```

### `library_changed`

**From 0.22.0.** Sent when a player's library is loaded or reloaded — on a
fresh scan, and on a rescan of an existing library.

**A reload sends it twice, and the two mean different things.** The first goes
out as the rebuild *starts*, so a client showing library contents can invalidate
what it holds instead of displaying a library that is being emptied and refilled
underneath it. `GET /api/library/<p>` reports `is_loaded: false` from then until
the rebuild ends. The second goes out when the load has finished and that field
is true again, which is the one a client that wants to *read* the library should
act on — on a large library the two can be minutes apart. Neither carries a
field distinguishing them: `is_loaded` from the `GET` a client makes anyway is
what says which state it is in, and a client is expected to be idempotent about
the event in any case.

```json
{
  "type": "library_changed",
  "library_version": "3f9a2b10-4-7",
  "library_generation": "3f9a2b10-4-g2"
}
```

Both fields are opaque strings, or `null` for a backend that tracks neither —
LMS always sends `null` for both, because it has no version machinery to
report. Compare either field for equality only; neither is ordered and neither
carries arithmetic meaning.

**This event is a doorbell, not a payload, and `library_version` here must
never be compared against `GET /api/library/<p>`'s.** That REST route folds
`library_version` into a hash of the caller's own forwarded prefix, so its
answer differs by caller even for the same library at the same instant. This
event has no one caller — it is broadcast to every subscriber at once, so its
`library_version` is the player's raw, unfolded counter and cannot be
anything else. The two are never equal, not even with no proxy anywhere in
the path, because `GET`'s prefixing hashes the empty string rather than
skipping it when there is no prefix to fold. (`library_generation` is not
folded on either side — see [Get Library Information](api.md#get-library-information)
— so this particular mismatch does not apply to it, but it is still a
snapshot taken when the reload happened, not a value worth holding onto: a
second reload before a client acts on it makes the comparison stale in the
ordinary way any cached value can be.)

A client that subscribes to this event should treat it as nothing more than
"library X may have changed" and then issue its own `GET` to learn the
current version, exactly as a fresh connection already re-reads state instead
of trusting a cached copy. Comparing this event's version against a value read
from `GET` is the mistake that made an earlier version of the metadata daemon's
library puller believe every library had changed on every check, forever,
because the two were built to never match. A client that does not subscribe to
`library_changed` sees no difference at all: nothing else about the API
changes.

The metadata daemon is one such client, and it is worth knowing what it does
with the event, because it is the shape any client should copy: it reacts by
issuing `GET /api/library/<p>`, does nothing at all when that reports
`is_loaded: false` or a `library_version` it has already enriched, and sweeps a
whole library only when the version has actually moved. It also asks once for
every library on **every** connect, because nothing replays an event missed
while a socket was down, and keeps a slow periodic sweep as a backstop for an
event that was neither delivered nor covered by a connect.

### `active_player_changed`

Sent when the active player changes. `new_player_id` is the player becoming active;
the common `player_id` still refers to the event's source.

```json
{
  "type": "active_player_changed",
  "new_player_id": "spotify:librespot"
}
```

### `database_updating`

Sent while a player's library is being scanned. All four payload fields are
optional. While ampd scans, it is sent about every three seconds, without
`percentage` until the number of files is known, and with 100 at the end.

```json
{
  "type": "database_updating",
  "artist": "Artist Name",
  "album": "Album Name",
  "song": "Song Title",
  "percentage": 75
}
```

### `volume_changed`

A system-wide event with no player source. `decibels` and `raw_value` are optional.

```json
{
  "type": "volume_changed",
  "control_name": "Digital",
  "display_name": "Digital",
  "percentage": 65.0,
  "decibels": -18.5,
  "raw_value": 168
}
```

`percentage` is a control position in the same domain as the REST volume
endpoints, not a position within the hardware's raw range. The
event does not name that domain — read `control_info.volume_scale` from
`/api/volume/info` once and apply it to every event from that control. The
scale does not change while the daemon is running.

The event carries no scale field on purpose: adding one would have changed the
event shape for clients that already parse it. A client that only displays the
percentage needs no change at all.

**The meaning of `percentage` changed.** Releases before the `volume_scale`
field reported a linear position within the raw mixer range, which on a typical
DAC control put most of the audible range above 60%. Controls that report
usable decibel data now default to a perceptual scale, so the same hardware
state produces a substantially lower number — around 42% where it used to say
79%. `decibels` and `raw_value` are unchanged, and `decibels` is now read from
the hardware rather than interpolated from the percentage. A client that stores
a percentage and replays it later must record the scale alongside it; see
[Volume scales](api.md#volume-scales).

### Events that do not exist

Earlier revisions of this document listed `metadata_changed`. It has never been
emitted and there is no such event type; `song_information_update` covers that
case. It is noted here because clients were written against it.

## Example Client Implementation

Here's a basic JavaScript example for connecting to the WebSocket API:

```javascript
// Connect to the WebSocket server
const socket = new WebSocket('ws://localhost:1080/api/events');

// Connection opened
socket.addEventListener('open', (event) => {
    // Subscribe to all events for the active player
    const subscription = {
        players: null,  // null for active player
        event_types: [
            "state_changed",
            "song_changed",
            "song_information_update",
            "position_changed",
            "loop_mode_changed",
            "shuffle_changed",
            "capabilities_changed",
            "queue_changed"
        ]
    };
    socket.send(JSON.stringify(subscription));
});

// Listen for messages
socket.addEventListener('message', (event) => {
    try {
        const data = JSON.parse(event.data);
        console.log('Message from server:', data);
        
        // Handle different event types
        if (data.type === 'state_changed') {
            console.log(`Player ${data.player_name} state: ${data.state}`);
        }
        else if (data.type === 'song_changed') {
            console.log(`Now playing: ${data.song.title} by ${data.song.artist}`);
        }
    } catch (e) {
        console.error('Error parsing message:', e);
    }
});

// Connection closed
socket.addEventListener('close', (event) => {
    console.log('Connection closed:', event.code, event.reason);
});

// Connection error
socket.addEventListener('error', (error) => {
    console.error('WebSocket error:', error);
});
```

## Error Handling

If the server encounters an error processing a subscription request, it will send an error message:

```json
{
  "type": "error",
  "message": "Error message details",
  "code": 1001
}
```

Common error codes:
- 1001: Invalid subscription format
- 1002: Unknown player specified
- 1003: Unknown event type specified

## Keeping a connection alive

**From 0.22.0 a client need not send anything to stay connected.** The server
sends a WebSocket ping on every open connection every 30 seconds, and the pong
that comes back is what keeps the connection alive. Ping and pong are protocol
frames: every WebSocket implementation answers a ping on its own, so a browser
page or a library client that subscribes once and then only listens stays
connected with no application-level keep-alive and no timer of its own.

**Against an earlier daemon a client that only listens must still send something
periodically**, because no ping arrives to be answered and only a frame
travelling client to server refreshes the timer. Clients ship separately from
this daemon and meet both, so unless you know every installation you talk to is
0.22.0 or later, keep the periodic send: a WebSocket ping if your library exposes
one, otherwise re-send the subscription message — see the last paragraph of this
section. It costs one frame every few minutes against a current daemon and is
the difference between working and going silently deaf against an older one.

**A client that stops answering is dropped.** The server keeps a last-activity
time per connected client, refreshed by any frame arriving *client to server* —
the automatic pong, a subscription message, anything — and prunes a client that
has produced nothing for an hour; the check runs every five minutes. Events
flowing the other way do not count. At one ping every 30 seconds that hour is
around 120 unanswered pings, so a dropped packet or a stalled page costs
nothing; it takes a peer that has genuinely gone away.

That is the point of the timeout: when a peer disappears without closing the
connection — a laptop suspended, a network dropped — the socket can stay open on
this side for a long time without any error, and the missing pongs are the only
evidence. Being pruned is itself silent, though: the socket stays open, no error
and no close frame is sent, and no further events arrive. A client that suspects
it has been dropped should reconnect and re-read state rather than wait.

Sending anything of your own also refreshes the timer, and re-sending the
subscription message is the way to do it from a browser, where the JavaScript
WebSocket API exposes no ping — it is answered with `subscription_updated`. From
0.22.0 nothing requires it; against an earlier daemon it is what keeps a
listen-only client alive.

## Events during a disconnection are lost

The server holds recent events for 30 seconds and delivers them to each
connected client from the point that client registered. A client that is not
connected is not registered, and a client that reconnects registers afresh — so
nothing that happened during the gap is replayed, however short the gap was.

After every reconnect, read the current state back from the REST API rather than
assuming the stream is a complete history: `GET /api/now-playing` for the song
and `GET /api/player` for the state.

## The server closes the connection when the daemon stops

From 0.22.0, a daemon that is shutting down — `systemctl stop`, a restart, a
package upgrade — sends a WebSocket **Close** frame with code `1001` ("going
away") on every open connection, then closes the socket. This is not an error
and needs no special handling beyond what a client already does for a dropped
connection: reconnect with backoff, and read the current state back as above.

Earlier daemons sent nothing and let the connection be torn down at the end of
their shutdown grace period. Clients saw an abrupt reset instead of a close,
and — because an open connection is I/O the web server waits out — the daemon
took about five seconds to stop for as long as any client had the socket open.

**Check your reconnect condition before assuming this changes nothing.** The
risk is not a client that treats a Close as a fault — that one reports an error
where it used to report a dropped connection, and both mean the same thing. It
is the inverse, and it is a common idiom:

```js
socket.onclose = (e) => { if (!e.wasClean) reconnect(); };
```

Against a daemon before 0.22.0 every shutdown produced code `1006` with
`wasClean: false`, so this reconnected. Against 0.22.0 it receives a clean
close and **stops reconnecting** — across exactly the events where reconnecting
matters most, a restart or a package upgrade. Reconnect on every close, clean
or not, and let the backoff handle a server that is still coming back up.

## Best Practices

1. **Handle reconnections**: Implement automatic reconnection if the connection drops
2. **Validate messages**: Always check the message format before processing
3. **Subscription management**: Only subscribe to events you need to minimize traffic
4. **Backoff strategy**: Use exponential backoff for reconnection attempts
5. **Answer the server's pings, and keep sending something of your own until
   every daemon you talk to is 0.22.0**: answering happens automatically in every
   WebSocket implementation, so that half is only a warning against turning it
   off; the periodic send is what an earlier daemon needs, and without it a
   listen-only client there is pruned after an hour and goes quietly deaf. See
   *Keeping a connection alive* above
6. **Re-read state after reconnecting**: The stream is not a history — see
   *Events during a disconnection are lost* above