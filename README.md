# DJ

A two-deck DJ app for Windows, written in Rust. It finds the tempo and key of your songs, plans a smooth route from the one
playing to the one you want to reach, and can do the transition for you.

![Two decks loaded, with beat grids, the mixer and a planned route to a target song](docs/screenshots/dj.png)

## Features

- **Two decks** with scrolling waveforms, beat grids, sync, 4 hot cues, beat loops (2 to 16) and a vinyl scratch mode.
- **Mixer**: 3-band kill EQ, one-knob filter, crossfader, and headphone cue on a 4-channel output.
- **Library**: scans a folder and works out the BPM and key of every song in the background.
- **Route planner**: pick a target song and it lists the steps to get there, with small changes of tempo and key.
- **Auto-mix**: one button waits for the next 16-beat phrase, then blends the two songs. It swaps the basses when the tempos
  are close and uses a filter sweep when they are not.
- **MIDI**: works with the Numark Mixtrack (Pro) 3.

## How it works

| Part | Approach |
|---|---|
| Tempo and beat grid | Autocorrelation of the kick-drum energy, refined with a 0.01 BPM comb search |
| Key | Goertzel chromagram matched against Krumhansl-Kessler profiles, shown in Camelot notation |
| Route | Dijkstra over the library, where each step costs its tempo and key distance |
| Audio | A single `cpal` callback mixes both decks; decoding is done by `symphonia` |

Known limits: changing the tempo also changes the pitch (no key lock), and there are no effects or recording.

## Run

Needs [Rust](https://rustup.rs).

```sh
cargo run --release
cargo test --release
```

Choose your music with **Music folder…**. It reads mp3, flac, wav, m4a, aac, ogg and aiff.

`tools/shopping_list.py` turns a playlist exported with Exportify into a page of links to stores where you can buy the songs
you are missing.

## License

[GPL-3.0-or-later](LICENSE). The MIDI mapping in `src/midi.rs` is ported from [Mixxx](https://mixxx.org) (GPL-2.0-or-later).
The songs in the screenshot are made up.
