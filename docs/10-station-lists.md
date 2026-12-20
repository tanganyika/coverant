# Station lists and AI assistants

The Stations tab checks a whole list of stations at once, such as the hilltop stations of a net, and shows which of them you might work from one of your sites.

## Checking a list

1. Press **Open list…** and choose a CSV file. Its first row names the columns. **Callsign** and **Grid Square** (or Locator, at least 6 characters) are needed; **Frequency** in MHz, **Mode** and **Location** are optional. Without a mode a station is taken as FM.
2. Choose your site under **From**.
3. Check **your equipment**, once for FM and digital voice (vertical) and once for SSB, CW and FT8 (horizontal). It starts with what your saved links or plots use at that site. What you set here is remembered for the site; press **↺** to go back.

The stations are listed best first and drawn on the map. Click one, in either place, for the details. The results follow as you change things. The first check of distant stations takes longer, as it downloads the terrain along each path.

## The other stations are a guess

A list doesn't say what the others are using. Coverant takes 25 W to a 4.5 dBi antenna 5 m up; change that under **The other stations**. **Extra loss** there comes off every margin, to allow for trees, buildings and local noise, which are not otherwise included. Beams are taken as aimed at each other.

## Reading the results

A 6-character locator is a square about 5 km across, so where a station stands in it matters. The margin in the list is for the worse direction, with them on the highest ground in the square. The details add:

- the same spot with only 5 W to a simple antenna 2 m up
- a middling spot: the middle result of 25 across the square
- your own saved site in that square, if you have one

The chance goes by the margin: very likely from 30 dB, likely from 20, good from 12, fair from 5 and marginal from 0. Down to -10 dB it needs a lift in conditions.

## From a terminal

`coverant --check-stations list.csv --from "My site"`

This prints the same table, using what you set on the Stations tab. Add `--json` for everything. The site can also be a locator, grid reference or lat, lon. On Windows the prompt comes back before the table does; press Enter afterwards.

## Using an AI assistant

`coverant --mcp` runs Coverant as a Model Context Protocol server. In Claude Code, add it with:

`claude mcp add --scope user coverant -- coverant --mcp`

You can then ask things like "who in this list can I work from my hilltop site?". The assistant can read your sites, antennas and links but not change them.
