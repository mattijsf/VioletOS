# How Maps builds a view

## Choosing a map

Maps projects the camera into metres around the current origin. A small
pan inside the loaded radius needs no archive read. Beyond it, Maps tries
the owner's Lastbook archive, then the bundled archive. The first scene
with shapes wins. This is a coverage heuristic. An archive can contain
shapes on one side of the screen and leave the other side blank.

## Before the first request

On the first coverage miss, Maps explains that OpenFreeMap sees the IP
address and the area being viewed. **Stay offline** keeps downloads off.
**Online maps…** reopens the same choice. Only **Go online** lets Maps
check network permission and fetch tiles, even when VioletOS grants
internet access automatically and Maps already has a location fix.

Maps stores only the choice in its private file `/data/maps.openfreemap`.
Missing or invalid data prompts again. If saving fails, Maps stays offline
and displays a warning. **Go offline** remains available over installed
maps too. It stops retries and further requests. A GET already in progress
may finish, but its result cannot update the screen. The current map stays
visible until the view is replaced or Maps leaves the foreground.

VioletOS checks network access separately from location. A pending
decision delays all provider requests. Denial leaves installed maps usable.
Sentinel applies this rule to built-in apps that declare both capabilities.
Compass declares no network capability.

## From OpenFreeMap to Atlas

The client reads the planet metadata and accepts only a revision under
the expected HTTPS host and path. Tile URLs contain zoom, column and row.
No search string or raw GPS fix goes into the request.

A worker fetches and decodes the visible vector tiles. The decoder bounds
the response size and geometry work, then projects each piece into the
same coordinate system as an installed map. Adjacent tiles share a rounded
clip edge so buffered roads and polygons do not paint twice. The output is
Atlas ground. The existing pixel cache, renderer and five styles draw it.

The foreground view owns the reply. A newer view can reuse overlapping
geometry, but an obsolete reply cannot replace the map. Leaving Maps
retires the view.

## Reopening a viewed area

After the owner chooses **Go online** or **Stay offline**, the same
worker can read saved tiles outside installed coverage. **Stay offline**
skips the network permission check. A denied system grant also leaves
saved tiles readable. Neither path contacts OpenFreeMap. Compass cannot
read the tiles or the consent file.

Maps stores up to 48 compressed responses in private files under
`/data/maps.ofm*`, capped at 32 MiB plus one temporary replacement.
Each header records the tile coordinates, provider revision, expiry
and recency. A rename publishes a complete replacement. The worker
rebuilds the index from headers on first use and inflates one tile at
a time. Expired and corrupt entries count as misses.

A complete saved view needs no metadata request. On a partial hit the
worker uses a single provider revision so roads align at tile edges.
Only responses with a usable cache lifetime are saved. Eviction or
expiry can leave gaps when viewing a place offline.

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
