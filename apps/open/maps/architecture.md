# How Maps builds a view

## Choosing a map

Maps reads a wider area than the screen needs so nearby pans can reuse
geometry. When a pan or zoom settles, Maps checks the bounds of local
features against the visible map, even inside that cached area. It leaves
a 24-point margin for the controls, scale and credits. The normal search
tray height stays fixed for this check so opening search never changes
the map source.

Maps tries the owner's Lastbook archive first, then the bundled archive.
It reads each at most once per loaded area and reuses the result on a
return pan. Feature bounds are a coverage estimate. A feature on one
side can still leave the other side blank.

## Before the first request

When the camera settles outside installed coverage and the user has
not opted in, **This area needs online maps** fades in just above the
search tray. The tray and notice use the same Faceplate motion. A drag
can start on the notice and pan back to the installed map. The notice
fades out without saving a choice or requesting network access.

Only a tap on the notice asks VioletOS for internet access. Maps waits
for a first-use choice before contacting OpenFreeMap.

- If VioletOS opens its permission dialog, the Maps manifest explains
  that OpenFreeMap receives the IP address and the area being viewed,
  including nearby tiles.
  Display takes focus. When focus returns, Maps checks the answer and
  saves the online choice only after **Allow**. It restores the zoom
  and pan relative to the next location fix. The pending request and
  relative view live only in memory.
- If access is already allowed, including through **Allow internet
  automatically**, Maps shows its own sheet with the same disclosure.
  **Privacy details** expands it locally. **Go online** saves the
  choice. Dismissal or **Stay offline** brings back the notice.
- If VioletOS denies access, Maps stays offline and shows **Network
  access is off**. It cannot grant itself access.

The manifest has one reason for both location and internet access, so
it also explains why Maps uses location. A location grant alone never
enables online maps. A restart during the permission dialog leaves the
OpenFreeMap choice unset. The next tap checks access again.

To stop downloads, turn off **Go online** in **Settings → Apps → Maps**.
An explicit denial overrides automatic internet access. Leaving Maps
drops the current view, cancels transfers and stops retries. A blocking
DNS lookup or connection attempt can still take time to return.

Changing system permission preserves the OpenFreeMap choice. If access
is restored, Maps checks permission again on the next coverage miss.
Installed maps still take priority and need no network access.

Maps stores only the choice in its private file `/data/maps.openfreemap`.
Missing or invalid data keeps Maps offline. If saving fails, Maps stays
offline and displays a warning.

VioletOS checks network access separately from location. A pending
decision delays all provider requests. Denial leaves installed maps usable.
Sentinel applies this rule to built-in apps that declare both capabilities.
Compass declares no network capability.

## Reusing the raster cache across online views

Each result paints a sharp opening frame. Atlas reuses the worker, grid
buffers, opening image and mask. At the same scale a grid cell can keep
its pixels if every intersecting piece has the same geometry and clip.
Changing a clip invalidates both its old and new bounds, even if the
underlying geometry is shared. Repainted cells start with opaque land.
The raster overview is cleared when the ground changes.

Only one grid job runs at a time. If a view arrives during a paint,
the cache keeps the newest request and sends the obsolete reply back
to the worker for recycling. A partial margin never enters the new
grid. Changing the style or source, leaving Maps or losing the location
fix still drops the cache.

The worker holds at most two grids of cells. One screen-sized image
and its mask can also be reused across updates. After two seconds of
inactivity the worker trims spare buffers one at a time. The UI and
worker exchange ownership under a short lock. Both painting and
freeing memory happen outside it.

## From OpenFreeMap to Atlas

The client reads the planet metadata and accepts only a revision under
the expected HTTPS host and path. Tile URLs contain zoom, column and row.
No search string or raw GPS fix goes into the request.

Atlas keeps the current view separate from the order of its downloads.
Moving within the same set of tiles keeps the current view. Online maps
use the same projection, pixel cache, renderer and five styles as an
installed map.

`online/downloads.rs` runs up to four HTTPS GETs at once. Each slot
reserves up to 2 MiB against the 32 MiB session budget until the source
consumes the reply. If other reservations leave too little room for a
tile, the source waits for replies before dispatching it. Only bytes
already spent can reduce the 2 MiB limit on a request. Queued and
cancelled transfers still occupy a slot.
The source accounts for the larger of the response body and the socket
bytes observed by the transfer token, up to the reservation. The budget
limits tile data, not all network overhead or process memory.

HTTP reports an oversized body separately from a broken connection,
including when gzip expansion crosses the limit. Reconnecting cannot
make that body fit. Atlas remembers the last rejected tile for the pinned
revision and skips retries while the view needs it. A reduced allowance
shows the session limit. A tile exceeding the full 2 MiB allowance shows
as unavailable. Smaller tiles elsewhere can still use the remaining
budget. Temporary failures keep the 30-second retry.

## Loading the visible map

`online/memory.rs` holds projected geometry for the active view and up
to 32 recent tiles. Recent tiles use only the space left by the active
view within 12 MiB. The estimate includes spare feature, point and name
capacity. A dense active view may exceed the retention budget on its own.
In that case the recent list empties. Raster buffers, live snapshots and
network replies have separate lifetimes. Changing the origin or dropping
the source releases this cache. Nothing is written to disk.

`online/plan.rs` prioritizes gaps, then detail, nearest the centre first
within each group. A cached parent up to three zoom levels out can cover
a missing child. Each child clips its own area, so a parent cannot paint
over a neighbour. Maps makes no extra download just for a preview.

The decoder publishes cumulative previews into one replaceable slot.
Maps checks the final reply first and accepts previews of the current
view at most once per 150 ms. The first can appear immediately. Only
the final reply returns ownership of the source and its byte accounting.
The painter defers the offscreen grid and overview during previews.
Sorting pieces by tile coordinate keeps the final pixels independent of
response order.

## Panning

After a visible view completes, a drag can start one prediction before
the camera settles. It looks up to 600 ms or 240 logical pixels ahead,
whichever comes first. At most three new tiles can fill the recent list.
A prediction cannot replace the displayed view or its status. Slowing
down keeps the original prediction alive. Turning back or passing the
target cancels obsolete transfers and keeps those still in view.

Prediction requires online consent and system network access. The
predicted area must fit inside the region already checked against
installed maps, with no local geometry there. The disclosure mentions
nearby tiles because the provider can infer an area just beyond the
screen. Predictions use the existing pool and budget and leave room
for four full tile requests. The UI never waits for a socket or joins
a worker.
