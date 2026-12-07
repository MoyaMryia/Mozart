---
name: wikimedia
display_name: Wikimedia / Wikipedia
asset_kinds:
  - avatar
api_hosts:
  - zh.wikipedia.org
  - en.wikipedia.org
  - commons.wikimedia.org
download_hosts:
  - upload.wikimedia.org
rate_limit_rpm: 30
---

# Wikimedia / Wikipedia Public Avatar Source

Use this source for general encyclopedia portraits or openly licensed imagery when the weight repository does not include a preview image.

## Wikipedia Page Summary (Fast Thumbnail)

- Chinese Wikipedia:
  `GET https://zh.wikipedia.org/api/rest_v1/page/summary/{encoded_title}`
- English Wikipedia:
  `GET https://en.wikipedia.org/api/rest_v1/page/summary/{encoded_title}`
- Read `thumbnail.source` (must end in `.png`, `.jpg`, `.jpeg`, or `.webp`; skip `.svg`) and `content_urls.desktop.page`.

## Wikipedia Title Search

- If the exact page title is unknown:
  `GET https://zh.wikipedia.org/w/api.php?action=query&list=search&srsearch=<query>&srlimit=5&format=json`
  (or use `en.wikipedia.org` for English queries).

## Wikimedia Commons File Search with License

- Query Commons files with thumbnail URL and license metadata:
  `GET https://commons.wikimedia.org/w/api.php?action=query&generator=search&gsrnamespace=6&gsrsearch=<query>&gsrlimit=5&prop=imageinfo&iiprop=url|mime|size|extmetadata&iiurlwidth=512&format=json`
- Inspect `query.pages.*.imageinfo[0]`:
  - Use `thumburl` (preferred raster thumbnail on `upload.wikimedia.org`) or `url` if already `.png`/`.jpg`/`.webp` and `<= 2 MiB`.
  - Skip any entry with `mime == "image/svg+xml"` or `.svg` URL.
  - Record license from `extmetadata.LicenseShortName.value` and page attribution.

## Fetching and Curating

- Download the chosen image via `ws_fetch` into the staging workspace and pass the relative path to `ws_curate`.
- Leave avatar empty if no accurate raster image is available.
