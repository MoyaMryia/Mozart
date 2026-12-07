---
name: bangumi
display_name: Bangumi
asset_kinds:
  - avatar
api_hosts:
  - api.bgm.tv
download_hosts:
  - lain.bgm.tv
  - "*.bgm.tv"
rate_limit_rpm: 30
---

# Bangumi Public Avatar Source

Use this source only when the weight repository or archive does not already include a suitable preview image.

## Character Search Endpoint

- Method: `POST`
- URL: `https://api.bgm.tv/v0/search/characters`
- Headers: `{"Content-Type": "application/json"}` (the host automatically sets `User-Agent: mozart-finder/0.1`)
- JSON body:
  ```json
  {"keyword": "<name>"}
  ```

## Reading Results

- Inspect `data[]`:
  - `id`: numeric character entry ID (reference page: `https://bgm.tv/character/{id}`)
  - `name`: primary title
  - `summary`: brief profile to confirm match accuracy
  - `images.grid`: preferred square face-cropped avatar URL on `lain.bgm.tv` (always prefer this field to avoid vertical full-body portraits cropping off the face)
  - `images.small` / `images.medium`: fallback URL on `lain.bgm.tv` only when `images.grid` is missing

## Fetching and Curating

- Fetch the selected raster image (`.jpg`, `.png`, or `.webp`, `<= 2 MiB`; never `.svg`) into the staging workspace using `ws_fetch`.
- Pass the local relative path to `ws_curate` as `avatar_path`.
- If no confident match exists, leave the avatar empty rather than attaching an unrelated image.
