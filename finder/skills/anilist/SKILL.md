---
name: anilist
display_name: AniList
asset_kinds:
  - avatar
api_hosts:
  - graphql.anilist.co
download_hosts:
  - s4.anilist.co
  - "*.anilist.co"
rate_limit_rpm: 30
---

# AniList Public Avatar Source

Use this source as a secondary keyless avatar fallback when repository previews, Bangumi, and Wikimedia do not yield a suitable portrait.

## GraphQL Character Image Query

- Method: `POST`
- URL: `https://graphql.anilist.co`
- Headers: `{"Content-Type": "application/json"}`
- JSON body:
  ```json
  {
    "query": "query ($search: String) { Page(perPage: 5) { characters(search: $search) { id name { full native } image { medium large } siteUrl } } }",
    "variables": {"search": "<name>"}
  }
  ```

## Reading Results

- Inspect `data.Page.characters[]`:
  - `name.full` and `name.native`: confirm candidate identity
  - `image.medium` (preferred compact raster image) or `image.large` on `s4.anilist.co`
  - `siteUrl`: attribution reference page

## Fetching and Curating

- Fetch the selected `.png`, `.jpg`, `.jpeg`, or `.webp` image (`<= 2 MiB`; reject `.svg`) via `ws_fetch` into the staging workspace, then pass its relative path to `ws_curate`.
- If no matching entry is found, omit the avatar cleanly.
