# How Maps builds a view

## Choosing a map

Maps projects the camera into metres around the current origin. A small
pan inside the loaded radius needs no archive read. Beyond it, Maps tries
the owner's Lastbook archive, then the bundled archive. The first scene
with shapes wins. This is a coverage heuristic. An archive can contain
shapes on one side of the screen and leave the other side blank.

Only a miss can start online work. Maps asks VioletOS for network access
separately from location access. The system can grant internet access
automatically. With automatic access disabled, a pending decision delays
all provider requests. Denial leaves the local archives usable. Sentinel
applies this rule to built-in apps that declare both capabilities. Compass
declares no network capability.

## From OpenFreeMap to Atlas

The loading message explains that OpenFreeMap receives the IP address and
can infer the viewed area. The client asks for the planet metadata and
accepts only a revision under the expected HTTPS host and path. Tile URLs
contain zoom, column and row. No search string or raw GPS fix goes into
the request.

A worker fetches and decodes the visible vector tiles. The decoder bounds
the response size and geometry work, then projects each piece into the
same coordinate system as an installed map. Adjacent tiles share a rounded
clip edge so buffered roads and polygons do not paint twice. The output is
Atlas ground. The existing pixel cache, renderer and five styles draw it.

The foreground view owns the reply. A newer view can reuse overlapping
geometry, but an obsolete reply cannot replace the map. Leaving Maps
retires the view. A request already in progress may finish.

## Reopening a viewed area

The source worker keeps up to 48 compressed responses in Maps' private
storage, with a 32 MiB limit plus a temporary replacement. A slot records
XYZ coordinates, provider revision, expiry and recency. A complete
replacement is renamed into place. A corrupt or expired entry is a miss.
Only responses with usable cache lifetimes are eligible for storage.

The worker chooses one revision for a view. Mixing editions at a tile
boundary can make a road end in the middle of the screen. A network
denial still permits reading valid slots. Compass cannot read them.
These are evictable tiles, so revisiting a place offline can show only
part of the view.

## Scheduling downloads

The view owns the set of wanted tile coordinates. A pan replaces that
set. Transfers for tiles shared with the new view can finish. Others
receive cancellation tokens, including when Maps leaves the foreground.
The decoder still checks the edition and tile when a response arrives.

Four download lanes share a 32 MiB session budget. The source reserves
the maximum response size before dispatch, including queued jobs and
completed responses waiting for decode. Reading a reply releases the
unused reservation. Carrier billing can also include protocol
overhead and retries. The first completed tile advances the queue even on error.

Only the provider code understands TileJSON, cache headers, response
codes and retry deadlines. The download pool knows which responses
are still useful and how much space they can take.

## Retaining decoded geometry

Atlas keeps three kinds of data with different lifetimes. Compressed
tiles can survive a restart. Projected vectors can survive a pan. Pixels
are specific to a style and scale. The source keys projected geometry by
origin and provider revision, so changing either discards the old frame
of reference.

The visible detail set can use 8 MiB of the 12 MiB detail allowance.
Those estimates include feature buffers and the encoded street and
place records left for later. The source promotes recent tiles when
the user pans back. It records sizes to avoid decoding a tile again
when it cannot fit. A separate 4 MiB allowance for overview geometry
keeps coarse tiles from displacing street detail. These limits exclude
the display, network buffers and other live snapshots.

## Choosing the next tile

The planner receives the visible coordinates, scale and available
coverage. It orders retained geometry, saved tiles and network work.
At street scale the centre detail takes priority. At wider scales an
overview can fill gaps between detailed tiles. Coarse geometry is always
placed underneath detail, even if it arrives later.

The source tries valid saved coverage before a fresh metadata lookup.
An incomplete live result can fall back to a single saved edition only
when it covers more of the view. A failed view gets a retry deadline
that respects the provider's backoff across subsequent pans. Optional
counters separate planning, disk reads, network waits and decoding
without logging tile coordinates.

## Publishing a partial view

A pan replaces the pending view in one worker slot. Each view has a
private reply channel. Dropping the previous receiver frees a blocked
sender and keeps obsolete frames out of the new view.

Each preview contains useful pieces received so far. The first raster
must reach the display. Later previews can be skipped if a newer one
is ready. The final reply carries the next retry or refresh deadline.

A tile that overlaps the previous view can keep its existing pixels.
The cache repaints the affected area when a new piece changes the
ground beneath it. Only the worker performs provider and disk I/O.

## Street names and places

A complete ground update releases two separate passes. The source
decodes street names first, then projects places into the current
coordinate system. It can reuse up to 2 MiB of street data and 1 MiB
of place data. Coarse tiles never contribute duplicate pins. A changed
tile invalidates both of its annotation entries.

The UI controls the rate of annotation work. During zoom it pauses,
during a pan it admits one tile at a time, and once the raster settles
it lets the worker finish. Each pass checks that the view is still
current. The map can already be visible while these passes run.

Street labels share collision space with the location dot and markers.
Search uses the loaded places. A selection follows its stable place
identifier when a tile update changes the order of results.

## Browsing without a location fix

Entering latitude and longitude in search sets a temporary map origin.
For example, 52.37308, 4.89255 opens Dam Square. A manual origin can
drive the camera and local place search but never supplies a GPS fix.
Locate resumes positioning. Leaving Maps clears the manual view.

Location reads run on a worker with one outstanding request. The UI
polls the reply without waiting. Reacquiring a fix hides the stale dot
and keeps the browsed area stable. Revocation clears a location-based
view. Leaving the app drops the reader, so even a late reply cannot
restore the old position.

## Marker and label transitions

Maps updates the visible groups before drawing. The renderer reads the
same positions for painting and hit testing. It draws ground, labels,
points and the location indicator in that order. Each pass receives
the same camera and the relevant part of the current view.

A source update can reorder or replace the place list. Maps carries
motion across that change by place ID. Members that stay in a cluster
guide its new centre while the count changes. Newly visible groups start
their fade at the visible edge. The opacity step is capped after a slow
frame, so a delayed frame cannot skip the whole transition.

A small blend helper keeps the old value, new value and progress. Street
names track their own visibility. A future layer can use the same helper
without depending on the grouping code or asking for another tile.

## Ownership of raster buffers

The UI presents the current grid and returns retired cells to one
painter thread. That thread owns spare canvases and scratch masks. A
reused cell is completely repainted before it can return to the display.
A larger overview has its own storage so it cannot be mistaken for a
regular cell.

The painter accounts for cells still visible or in use before starting
a replacement job. A rejected job is reconsidered against the latest
camera. After motion stops the painter trims spare buffers gradually.
The input path never has to drain the whole spare list.

The frame loop reports elapsed time after presentation. That lets the
painter yield between pieces of work on a shared core. Profiling builds
also count allocations, reuse and time spent retiring buffers.

## Replacing visible pixels

Street detail can arrive at different times across a view. For each
changed visible cell the compositor keeps the old pixels and blends in
the new ones for 120 ms. Unchanged cells are copied once. The overview
fills exposed strips, and a scale change swaps a complete grid so the
map does not mix line widths.

A fading cell still counts against the pool. When all the available
cells are in use, the next paint job waits and is recalculated from
the newest camera. Fades already on screen keep advancing. The
compositor is tested against a full redraw at several opacities.

## Large camera moves

Locate and selecting a place share the same camera controller. A short
move uses the existing springs. For a distant target the camera pulls
back until both endpoints fit, crosses the intervening area and settles
at the target scale. A drag takes over immediately. Repeated double taps
extend the zoom target from the current animation.

The source plans the destination and the wider overview together. The
painter can prepare the arrival while the camera still uses departure
geometry. Progress accounts for available coverage, with a bounded wait
if the source cannot supply it. The map does no route planning.

The host replay drives a return from 3 km away with a fixed set of poses.
It isolates drawing and overlay cost from network delay and emulation.

## Anticipating a pan

Once the visible view and its annotations are complete, the planner can
request up to three extra detail tiles ahead of a swipe and the overview
tiles that support them. This can disclose an area just beyond the screen.
The same permission, download slots and byte limits apply.

Speculative work has a separate reply channel. It may extend the margin
of the current raster. It cannot change search results, pins or the active
view. A turn drops the old prediction. An incompatible source revision
cannot extend the grid. The last complete overview stays available until
a suitable replacement is ready.

## Fitting work between frames

The UI measures the frame through presentation, then passes elapsed time
and pan velocity to the raster cache. The cache uses the nearer edge on
a diagonal pan, reserves a frame to swap grids and spreads optional work
over the remaining time. It checks speed again between slices. A newly
exposed edge or scale change can demand immediate work.

Only the painter yields. The UI can keep drawing the last usable grid,
and a lost painter falls back to direct drawing. The budget governs spare
work. It cannot guarantee a frame rate when presentation or scheduling
alone consumes the available time.

For diagnosis, compare the same camera poses with profiling enabled.
Separate input and view updates, source waits, vector decoding, raster
work, labels, points and presentation. A long interval between frames
alone cannot identify which stage was slow.
