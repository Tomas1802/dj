"""Turn an Exportify CSV of a Spotify playlist into a shopping list.

Usage: python tools/shopping_list.py playlist.csv "C:/path/to/music"
Writes shopping_list.html next to the CSV: tracks already in the music folder are
ticked, missing ones get search links to stores where DJs can legally buy them.
"""
import csv
import html
import re
import sys
import unicodedata
from pathlib import Path
from urllib.parse import quote_plus

AUDIO = {".mp3", ".flac", ".wav", ".m4a", ".aac", ".ogg", ".aiff", ".aif"}
STORES = {
    "Beatsource": "https://www.beatsource.com/search?q={}",
    "Beatport": "https://www.beatport.com/search?q={}",
    "Bandcamp": "https://bandcamp.com/search?q={}",
    "Apple/iTunes": "https://music.apple.com/search?term={}",
    "Amazon": "https://www.amazon.com/s?k={}&i=digital-music",
}


def norm(s: str, title: bool = False) -> str:
    """Lowercase, strip accents, drop (feat. ...) / [Remix] bits and punctuation.
    For Spotify titles also drop " - Remastered"-style suffixes."""
    s = unicodedata.normalize("NFKD", s).encode("ascii", "ignore").decode().lower()
    s = re.sub(r"[\(\[].*?[\)\]]|\bfeat\.?.*|\bft\.?.*" + (r"| - .*" if title else ""), " ", s)
    return " ".join(re.sub(r"[^a-z0-9 ]", " ", s).split())


def col(row: dict, *names: str) -> str:
    for n in names:
        if row.get(n):
            return row[n]
    return ""


def main(csv_path: str, music_dir: str) -> None:
    files = [norm(p.stem) for p in Path(music_dir).rglob("*") if p.suffix.lower() in AUDIO]
    with open(csv_path, newline="", encoding="utf-8-sig") as f:
        rows = list(csv.DictReader(f))
    if not rows:
        sys.exit("CSV is empty")

    have, missing = [], []
    for r in rows:
        title = col(r, "Track Name", "Track name", "Name", "Nombre de la canción")
        artist = col(r, "Artist Name(s)", "Artist Name", "Artists", "Nombre(s) del artista").split(",")[0].split(";")[0]
        t, a = norm(title, title=True), norm(artist)
        # ponytail: substring match on file names; read ID3 tags if names are messy
        found = bool(t) and any(t in f and (not a or a in f) for f in files)
        (have if found else missing).append((artist, title))

    li = []
    for artist, title in missing:
        q = quote_plus(f"{artist} {title}")
        links = " · ".join(f'<a href="{u.format(q)}" target="_blank">{n}</a>' for n, u in STORES.items())
        li.append(f"<li><b>{html.escape(artist)}</b> – {html.escape(title)}<br><small>{links}</small></li>")
    ok = "".join(f"<li>✔ {html.escape(a)} – {html.escape(t)}</li>" for a, t in have)
    out = Path(csv_path).with_name("shopping_list.html")
    out.write_text(
        f"<meta charset=utf-8><title>Shopping list</title>"
        f"<style>body{{font-family:sans-serif;max-width:800px;margin:2em auto}}li{{margin:.6em 0}}</style>"
        f"<h1>Missing: {len(missing)} / {len(rows)}</h1><ol>{''.join(li)}</ol>"
        f"<h2>Already in your folder: {len(have)}</h2><ul>{ok}</ul>",
        encoding="utf-8",
    )
    print(f"{len(have)} owned, {len(missing)} missing -> {out}")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
