# Live Captions (preview)

Captions what other people say in a call, above the call controls, and can translate it.
It is a fork-only preview plugin: it needs a Serein build with the `speech_recognition`
capability and is not in the catalog. Import
[`packages/live-captions.serein-extension`](../packages/live-captions.serein-extension)
in Settings > Extensions.

## Using it

1. Enable the plugin and open **Caption settings** from its entry.
2. Press **Download model** once. `Base` is 60 MB and fast; `Small` is 190 MB and more
   accurate, especially for languages other than English. Serein downloads the file from
   huggingface.co and checks its hash.
3. Join a call. Each speaker's words appear after a short pause, and while they talk when
   **Show text while someone is still talking** is on.

## Translation

| Setting | What happens |
| --- | --- |
| Off | Captions in the spoken language. |
| Google Translate | Finished captions in another language are sent as text to `translate.googleapis.com` and shown translated, with the original beside it if you like. This keyless endpoint is unofficial and free; it can be rate limited or stop working, and captions then stay untranslated. |
| On this device | The speech model writes English itself. Nothing leaves the device, but the original wording is not shown and the result is English only. |

## What it does with audio

Audio arrives as 16 kHz samples in memory, is cut into clips of at most 14 seconds at
pauses and handed to Serein's recognizer. Nothing is written to disk and no audio leaves
the device. Your own microphone is not captioned, and nothing is heard while you are
deafened. A call with more than 24 speakers captions the first 24.

Recognition is done by a general speech model: expect mistakes with names, crosstalk,
music and noisy microphones, and occasional invented words on unclear sound.

Other plugins can receive the captions on the
[`serein.captions/1`](../../../docs/extension-topics.md) topic once you approve the
connection, for example a recorder that writes subtitles.

## Building

From `examples/extensions`:

```sh
cargo build --locked --release --target wasm32-unknown-unknown -p live-captions
python ../../extensions/pack.py live-captions/manifest.json target/wasm32-unknown-unknown/release/live_captions.wasm packages/live-captions.serein-extension
```
