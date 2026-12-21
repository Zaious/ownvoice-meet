# Architecture

OwnVoice Meet helps someone take part in an online meeting held in a language they can follow but can't always answer in on the spot. It does three jobs, each in its own window:

| Window | Required | What it does |
|---|---|---|
| Captions (`main`) | yes | Captures the system audio (what the meeting app plays), shows English captions (gray while someone is still talking, white once a sentence ends) with the Chinese meaning streamed under each line. |
| Reply (`reply`) | optional | You type Chinese; it shows short spoken English to read aloud, in large type. |
| Script (`script`) | optional | A bilingual script and notes: tabs, stage cues, prepared Q&A, copy-to-clipboard blocks. |

Separate windows let each one sit where it helps: captions along the bottom of the screen, the reply text next to the webcam so you look at the other person while reading, the script on a second monitor.

## One state, owned by Rust

```
 system audio ──► capture ──► speech-to-text ──► translate ──┐
 (WASAPI loopback)   (Rust)     (cloud / local)    (LLM)       ▼
                                                     Session (Rust, Mutex)
 reply window ── compose_reply ───────── LLM ───────►  segments · reply · script
 script window ── set_script ────────────────────────►        │
                                                              ▼ events: caption, reply, script, status
                                          captions · reply · script windows render
```

- `src-tauri/src/session.rs` holds the only copy of the meeting state. Windows never own state: on open they call `snapshot`, then follow events.
- Audio, speech-to-text and language-model calls will all run on the Rust side. Audio stays out of the web views, and API keys never reach them.
- The script is context for both directions: it is sent with every translation request as a cached system block (names, terms and prepared answers come out the way the script has them).

## Providers (cloud first, local through the same doors)

Every option, with list prices and a description in one format (speed, strength, caution, needs), is defined once in `src-tauri/src/catalog.rs`. The settings switcher, the usage costs and these docs read from it.

| Job | Options | Wire format |
|---|---|---|
| Listening | Gemini 3.5 Transcribe Live, OpenAI gpt-live-transcribe | streaming WebSocket (`gemini.rs`, `openai_rt.rs`) |
| | OpenAI gpt-4o-mini-transcribe, local Whisper | one WAV per sentence to `/audio/transcriptions` (`stt_chunk.rs`, cut by `vad.rs`) |
| | Windows Live Captions (Windows 11 22H2+, free, on the device; not listed elsewhere) | its caption text read with UI Automation every 25 ms (`live_captions.rs`), cut into sentences (`sentences.rs`) |
| | Apple SpeechAnalyzer | planned (macOS) |
| Translation and replies | Claude Haiku 5.5, Sonnet 5.5 | Anthropic Messages API, streaming |
| | gpt-6-luna, gpt-6.1-sol, Gemini 3.5 Flash-Lite, Gemini 3.8 Flash, local vLLM / Ollama | Chat Completions, streaming (OpenAI, Gemini's OpenAI-compatible endpoint, local servers) |
| | Apple Foundation Models | planned (macOS) |

A local setup is a URL and a model name in settings; `docs/LOCAL.md` explains the servers. Each request uses the model's lowest thinking setting unless the user picks one (Claude `low`, OpenAI `none`, Gemini `minimal`), since a subtitle that arrives late is worth less.

Keys are the user's own (bring your own key), stored in the OS keychain and never sent back to a web view. Debug builds also read a git-ignored `.env.local` (template: `env.example`).

## Captions and early translation

Every listening option goes through `captions.rs`: a line opens, its gray text updates, and when the sentence ends it turns white and is translated (streaming). A sentence that keeps growing for 4 s without ending is translated as it stands, at most every 2 s, so long unbroken speech shows Chinese before the speaker pauses; the final translation replaces it once it has caught up. A translation that finishes cancels older ones still running for the same line, and an older one never overwrites a newer one. The sentence-by-sentence options (gpt-4o-mini-transcribe, local Whisper) have no gray text, so they only get the final translation.

Windows Live Captions shows one rolling block of text rather than separate results, and keeps revising it: the word being recognised ends with a provisional period, and periods in the middle come and go for a few seconds. `sentences.rs` finds its place by words (ignoring case and punctuation) and finishes a sentence only when its end has stayed put for 1.5 s with more words after it, or the text has been quiet for 1.5 s (3 s without a sentence end). A recording of real Live Captions output (`src-tauri/testdata/live-captions-en-trace.json`) is replayed in the tests: four whole sentences, no repeats.

First use needs, once, the user's consent in Live Captions' own prompt and speech files for the meeting language; the app cannot click either. Choosing it in Settings shows a checklist that ticks itself off from what Windows reports, with buttons that open the right place, and the app switches Live Captions' language itself once the speech files are there. Listening does not start until the checklist is done. That logic is ported from LiveCaptions-Translator (Apache-2.0); see `THIRD_PARTY_NOTICES.md`.

Usage (`usage.rs`) counts audio seconds sent to speech services and the token counts each language-model response reports (early translations counted apart as `early`), per model and per local day, and prices them from the catalog. These are estimates; each provider's billing page is the authority.

## Behaviors carried over from the prototype

The first version was a PyQt app used at a live conference demo. These held up and are kept:

- The caption translation prompt must never comment on recognition errors; its whole output is shown as a subtitle.
- Replies are short spoken sentences (about 15 words at most), keep the speaker's meaning and tone, and reuse the script's wording when what was typed matches a point in it.
- A glossary (`中文 = English` per line) applies in both directions and also primes speech recognition with names.
- Captions stay pinned to the bottom unless the reader scrolls up; only the reader's own scrolling changes that (`src/shared/follow.ts`). The prototype lost the bottom when wrapped lines finished laying out late.

## Windows and permissions

- Opening and closing the optional windows follows Basesmall's panel manager (`src/shared/windows.ts`): the created event can fire before its listener is attached, so the window is also looked up by label.
- Closing the captions window quits the app; the optional windows go with it.
- `Ctrl+Shift+Space` (global) opens and focuses the reply window while the meeting app has focus.
- Capabilities are per window type: `capabilities/main.json` may create windows and register the shortcut; `capabilities/optional.json` only draws and calls the app's own commands.

## Status

Checked against real services and hardware (2026-10-17):
- Listening end to end with real system audio (`scripts/e2e-listen.ps1`, two TTS sentences, translated by Claude Haiku 5.5): Gemini 3.5 Transcribe Live, OpenAI gpt-live-transcribe, OpenAI gpt-4o-mini-transcribe and local Whisper all transcribed both sentences word for word.
- Gemini Live's `interimInputTranscription.text` carries the whole hypothesis so far (each message replaces the gray line), confirmed from the raw message log. It also sends `voiceActivity` messages, which are ignored.
- OpenAI realtime accepts the transcription session at `?intent=transcription`.
- Translation of one sentence, 3-5 runs each (full sentence): Gemini 3.5 Flash-Lite 0.84-1.15 s, Claude Haiku 5.5 0.94-1.21 s, gpt-6-luna 0.91-1.95 s, gpt-6.1-sol 1.33-2.19 s, Gemini 3.8 Flash 4.2-7.1 s (too slow for live captions). gpt-6.1-sol rejects `reasoning_effort: none` and Gemini 3.8 Flash rejects `minimal`; the catalog uses `low` for both. Claude Sonnet 5.5 was not reachable from the test account (a workspace rate limit).
- Early translation of a long sentence (`e2e-listen.ps1 -LongSentence`, a 17 s sentence without a pause, `OWNVOICE_DEBUG=1` log): Chinese appeared under the still-gray line about 5 s (Gemini Live) and 6 s (OpenAI realtime) before the sentence ended, the final translation replaced it about 1 s after the end, and an early request still running when the sentence ended was cancelled.
- Windows Live Captions, on a real Windows 11 (build 26200, Chinese display language) set up from scratch by following the Settings checklist: consent, English (UK) speech files, language switched by the app. Three English TTS passages (one 17 s sentence, two short ones) became three whole caption lines with their Chinese, with Chinese already under the long sentence while it was still being spoken; Live Captions was hidden while listening and closed afterwards. Two Live Captions changes were found on the way and handled: the text is in `CaptionsScrollViewer` and only appears once something has been heard, and its periods are provisional (see above). Live Captions missed the first seconds of speech right after it started.
- Every cloud path reports a rejected key as a readable error, without retrying.
- Settings links open the three providers' key pages (and only those: `capabilities/settings-links.json`).

Checked on the published releases (2026-10-17):
- In-app update, end to end on the installed copy: Settings > Check for updates found 0.1.2 from 0.1.1 and 0.1.3 from 0.1.2, Update downloaded, verified and installed it, and the app restarted on the new version (the version line in Settings and the new window layout confirmed it). The `.sig` of each release carries the key id of the public key built into the app.
- Ollama through the local chat path (`local-llm`, OpenAI-compatible `/v1`): a 7B Japanese-oriented model translated two spoken sentences and the usage table counted them. Its Chinese was rough, so quality depends on the model chosen.

Checked on 2026-11-21 (`scripts/e2e-archive.ps1`, the computer's own audio, saving set to recording and transcript, two TTS sentences with 新段落 pressed between them):
- Gemini Live and Claude Haiku 5.5 captioned and translated both sentences; the session folder held `01-Keynote.wav` (18.4 s) and `02-Panel discussion.wav` (15.8 s), named from the agenda, each header matching its file size, plus each segment's transcript and `transcript.md` with both sections and timestamps. The record-only option wrote the same two files with no captions.
- Loopback sends nothing while nothing plays; before silence filling the first file held 5.8 s of an 18 s segment.
- Microphones are listed by their full Windows names ("麥克風 (JieLi BR21)"). A microphone was not heard end to end: Windows denies the Claude desktop app (where these checks run) the microphone, so every device read as silence there; microphone access for desktop apps is allowed on that machine.

Checked on 2026-11-22 (`scripts/e2e-idle.ps1`, the computer's own audio, Gemini Live, pause after 0.1 min and end after 0.6 min of no new caption): after the first sentence the status turned to the pause message and nothing was sent; a second sentence woke it, its opening words reached the captions through the 2-second preroll, and the status went back to listening; 0.6 min after the last caption listening ended by itself (status and button back to ▶). 26.9 audio seconds were billed of the 66.7 s the window was listening.

Checked on 2026-11-22 (`scripts/e2e-summary.ps1`, the computer's own audio, Gemini Live and Claude Haiku 5.5, saving set to the transcript, the summary interval shortened to 0.25 min, four TTS sentences of a mock panel): the 摘要 window showed 「16:32 更新，共 3 句」 with points that matched what was said, and after ■ the session folder held `summary.md` with three points, the last one the open question from the fourth sentence (folded in by the flush on stop). Batches wait for at least three new sentences (counted inside lines, since one line can hold several), so a quiet room costs nothing.

Checked on 2026-11-22 (`scripts/e2e-settings-autosave.ps1`, after a user of the 0.3.0 portable found no save button and lost what they had set): a glossary line and a save folder were written into Settings through UI Automation and the window was closed without pressing save. The released 0.3.0 portable came back empty and its settings.json held neither; the fixed build showed 「已自動儲存」 in the save bar, brought both back when Settings opened again, and wrote both to settings.json. Settings now save as they change, and the save button sits in a bar below the scrolling form.

Checked on 2026-11-23 (`scripts/e2e-summary.ps1 -Language ja-JP -AudioDir`, four Japanese sentences made with OpenAI text-to-speech and played through the computer's own audio, Gemini Live and Claude Haiku 5.5): the transcript held the four Japanese sentences as four lines, each with an accurate Traditional Chinese line under it, and the summary window updated by itself after two lines (three sentences, counted at 。) with points matching what was said. Listening does not assume English: the caption prompt translates from whatever language arrives, an early translation left in Japanese or Korean is held back, and batches count sentences at 。？！ too.

Replies and 補對照 follow Settings, 我說的語言 (`speak_language`, English unless changed). Checked on 2026-11-23 with Claude Haiku 5.5 (`cargo test --lib -- --ignored --nocapture live_reply_in`, `gloss_live`): the same typed Chinese came back as Japanese and as German; 補對照 with Japanese gave a Japanese line its Chinese meaning and turned a Chinese line into Japanese, and with English did as before. In Settings the two languages are dropdowns; a code set by hand earlier (pt-BR) stays selected.

Sign in with ChatGPT (`chatgpt.rs`, catalog id `chatgpt-luna`): OAuth with PKCE S256 against auth.openai.com, a loopback callback on 127.0.0.1, dynamic client registration (`dynamic_agent_client`), then streamed Responses requests (`store: false`) on gpt-6-luna paid from the user's ChatGPT plan. Written from OpenAI's protocol documentation; the DevKit's noncommercial code is not used. The connection lives in the keychain in pieces (Windows Credential Manager holds 2560 bytes per entry and the access token is longer); one refresh runs at a time, since a refresh token works once. The ID token is read for the nonce and the email only; its signature is not checked, and nothing in it is trusted for access (the access token is checked by OpenAI on every request). Transcription is not open to this route.

Checked on 2026-11-23: signing in through the browser granted `chatgpt.tokens.use.direct`; the account listed gpt-6-luna among ten models. Twelve caption sentences translated through the plan and through an API key on gpt-6-luna (`cargo test --lib -- --ignored --nocapture chatgpt_probe`): all 24 succeeded with no 429, median first text / whole line 1655 / 2265 ms on the plan against 829 / 1128 ms with the key, translations alike. `scripts/e2e-summary.ps1 -Llm chatgpt-luna` (Gemini Live listening to four TTS sentences): all four captions translated and the live summary written through the plan. Settings showed the connection as 「已連上 ChatGPT（Using ChatGPT plan）」. Not checked: an hour of use against the plan's limits, the not-eligible and limit-reached messages against the real service, the Mac keychain with the pieces.

Speaker labels (`speakers.rs`, sherpa-onnx 2.0.3 linked statically): silero VAD cuts our own audio into stretches (at most 10 s), CAM++ (3D-Speaker, VoxCeleb, 29 MB) prints each, and a stretch joins the closest speaker (cosine 0.4, running-mean prints) or, if it is 2 s or longer, starts a new one; shorter ones keep the current speaker. A finished caption line takes the speaker of the stretch that overlaps it most, looking again every 1.5 s for up to 15 s while its stretch is still open. The two models (31 MB) download on first use and are checked against SHA-256 digests before use. One onnxruntime thread: with two, its idle threads spin and burn a whole core.

Extensions (`ext.rs`, experimental): a folder in `<config>/extensions/<id>/` with an `index.html` is a page the app can open in a window of its own once it is ticked in Settings. The `ovext` scheme serves the folder (plain file names only, its own CSP); the page gets the same events and commands as the app's windows, plus `ext_ask` (one question to the chosen language model, counted in usage) `ext_data_read` / `ext_data_write` (text files in `<config>/extension-data/<id>/`), `ext_fetch` (an HTTPS request the app sends for it, only to hosts its `extension.json` lists under `connect`; a header may say `{key:<provider>}` and the app fills in that key from Settings, only for that provider's own API host, so the page never holds a key) and `ext_open_url` (an https address in the browser). Its window follows the hide-from-capture setting. Nothing ships with the app; an extension is trusted like the app itself. What a page can call is written for its authors in `docs/EXTENSIONS.md` (Traditional Chinese), with a small one in `examples/extensions/hello/`.

Checked on 2026-11-24 with the user's 47-minute roundtable recording (laptop microphone in the hall; Gemini Live listening at the time). Offline first: the example's plain approach found 61 to 124 "speakers"; with the remedies above it found six who spoke for a minute or more, and the user confirmed they match the programme's order (the moderator and five panelists). In the app (`scripts/e2e-summary.ps1 -AudioDir <clip> -SpeakerModels <dir>`, a 4.5-minute clip played through the computer's own audio): 26 of 27 lines got a speaker (the last ended as listening stopped), the moderator, Cukurova and Gašević each kept one label throughout, and one line, the first of a new speaker, carried the previous speaker's label. Renaming 講者 4 from its tag (`-Rename`) changed all nine of its tags and every line of it in `transcript.md`. The release build did the same, and ticking the setting downloaded both models in 3 s and passed the digest check (`scripts/e2e-speaker-models.ps1`). The release exe grew from 8.2 MB to 26.4 MB (onnxruntime). Not checked: the Mac build with sherpa-onnx, an office laptop's CPU, a meeting with two similar voices.

Local recognition (`local_stt.rs`, catalog id `sherpa-local`): the energy segmenter of chunked recognition cuts sentences; each goes to Parakeet TDT 0.6B v3 (European languages), NVIDIA's Japanese Parakeet (TDT-CTC 0.6B ja, its CTC decoder) or SenseVoice (Chinese, Korean, Cantonese), by the listening language. On automatic SenseVoice names the language first: Chinese and Korean keep its text, Japanese goes on to the Japanese model if it was downloaded (SenseVoice's text otherwise), anything else goes on to Parakeet v3, which knows neither Japanese nor Korean. Japanese as the listening language needs only the Japanese model (two files, 656 MB). Models load once per listening (about 1 GB), survive the pause for quiet, and are let go on ■. The six files (910 MB) come from Hugging Face, checked against SHA-256 digests taken from the copies that were tested (Hugging Face's own LFS digests matched). Every Hugging Face address names a commit, never `main` (a unit test checks it): on 2026-12-14 the Parakeet v3 encoder was re-uploaded under `main`, its digest stopped matching, and every download of local recognition failed until the addresses were pinned. SenseVoice is the 2024-07-17 export: the 2025-09-09 one named English "yue" and turned Japanese and Korean to nonsense, even on its own test files.

Checked on 2026-11-24: the 4.5-minute clip of the user's roundtable played into the app with local recognition on automatic and speaker labels on (`scripts/e2e-summary.ps1 -Stt sherpa-local -Language auto -ModelsDir <dir> -Speakers`): the panelists' English came out close to Gemini's earlier run of the same clip, the moderator's Mandarin came out as Traditional Chinese, and the speaker tags held as before; the moderator's accented English was poor, as it was with Gemini. Settings downloaded the 910 MB in 52 s and passed every digest (`scripts/e2e-speaker-models.ps1 -Local`). Not checked: per-sentence delay inside the app (0.6 to 1 s measured outside it), an office laptop, Japanese or Korean inside the app.

Japanese, checked on 2026-12-20 outside the app (350 sentences, 51 minutes: 200 from the ReazonSpeech test set of TV speech, 150 from FLEURS read speech; one thread of an i5-12400; character errors after removing punctuation): the Japanese Parakeet 7.7% (9.8% on the TV speech, 6.4% on the read speech) at 0.18 s of CPU per second of speech, SenseVoice 12.8% (21.5%, 7.2%) at 0.09 s. Haas-ja v1.0 (Q8_0, through speech.cpp, as OpenlySub uses it) read 4.6% at 0.37 s, but needs a second ggml runtime beside llama.cpp's, so it is not used. The Japanese Parakeet and Haas-ja were both trained on ReazonSpeech, which favours them on its TV speech; the read speech gives the same order. The `local_stt_live` test (ignored; real models and WAV files) runs each route on Japanese, English, Chinese and Korean sample clips.

Local translation (`local_llm.rs`, catalog id `qwen3-local`): Qwen3 1.7B (Q4_K_M GGUF, 1.1 GB) in llama.cpp, built from source by the `llama-cpp-2` crate. One thread owns the model and its context; requests stream, an overtaken early translation stops mid-way, and one overtaken while it waits is not computed at all (the caller looks at its stop flag every 50 ms while it waits). Caption lines and replies go first, on sequence 0; background work (the live summary, 補對照, through `llm::stream_background`) runs on sequence 1 a chunk of its prompt (128 tokens) or one token of its answer at a time, and every caption line waiting is answered between two steps. The two sequences share one cache of 7168 positions (4096 for a caption line, 3072 for background work). Caption lines carry the last 4 lines of context instead of the setting's 12: the context differs from one line to the next, so it is computed again every time. The prompt opens an empty think block (Qwen3 otherwise reasons at length before answering), and the cache keeps the part of the prompt that matches the previous one, so the system prompt and the script are computed once. A final translation that came back with no Chinese is asked for once more. On Windows llama.cpp must use the static C runtime like the prebuilt sherpa-onnx (MSVC refuses to mix /MT and /MD C++ objects): `.cargo/config.toml` sets `LLAMA_STATIC_CRT` and a toolchain file for `CMAKE_MSVC_RUNTIME_LIBRARY`, which llama.cpp's CMake otherwise sets to the DLL runtime over the /MT flag. Building needs CMake and libclang (GitHub's runners have both).

Checked on 2026-11-25. Before choosing it, on ten caption lines of the user's roundtable, CPU only: Opus-MT (a dedicated translation model, 79 MB with CTranslate2) looped on 4 of 10 spoken fragments and was dropped; Qwen3 1.7B kept the meaning on most lines. In the app's own code (`cargo test --lib -- --ignored local_llm_live`, 4 threads of an i5-12400): the first line took 3.8 s with the model loading, later ones 0.74 to 0.79 s, first text after 0.24 to 0.26 s (the prompt cache: before it, 2.4 s with 1.9 s to the first text). Fully local in the app (`scripts/e2e-summary.ps1 -Stt sherpa-local -Language auto -Llm qwen3-local -ModelsDir <dir> -Speakers`, the 4.5-minute clip): all 30 lines translated, with speaker tags; before the retry 3 of 30 came back as English, after it none. Settings downloaded the model in 47 s and passed its digest (`scripts/e2e-speaker-models.ps1 -Translation`). Not checked: an office laptop, the Mac build with llama.cpp, a long meeting's memory use.

Checked on 2026-12-11, after issue #1 (Windows Live Captions with local translation: captions stopped now and then and came back later): the live summary ran every five minutes on the same model and, queued like a caption line, held it until done. With the 27 lines of the clip as the summary's batch and a caption line every 3 s while it ran (`cargo test --lib -- --ignored --nocapture local_llm_load`, the CPU 55 to 90 % busy with other work, both runs back to back): queued as before, the first line waited 37.6 s, as long as the summary took (36 s); with caption lines first, the slowest line took 6.5 s and the median 4.0 s, and the summary took 71 s instead. Peak private memory rose from 1.53 GB to 1.87 GB with the larger cache (`local_llm_live`).

macOS (`build-macos` in CI, universal `dmg` in the release workflow): the Mac build listens through a microphone only (loopback returns an error that points to Settings), keeps the system awake with `caffeinate`, keeps keys in the Keychain and asks for the microphone with `NSMicrophoneUsageDescription`.

Checked on a Mac on 2026-11-22 (MacBook Pro 2020, Intel, macOS 26.2; a debug app bundle built there from 08e3ab3, driven over SSH with synthetic clicks; the Mac's own speaker read four sentences with `say` and its built-in microphone listened): macOS asked for the microphone with the app's own text; Settings offered the microphone only, with loopback marked as not on Mac; the microphone check read 2% peak at the Mac's input volume of 33 ("too quiet") and 10% at 80 ("normal"); Gemini Live captioned and Claude Haiku 5.5 translated what was said, the 摘要 window showed three accurate points after 現在更新, and the session folder held `transcript.md` and `summary.md`. Through the microphone Gemini joined all four sentences into one line, with no space after each full stop; both are handled since (spaces restored, batches counted in sentences). In a first run the opening sentence and a half never became captions: the line was open from the first sentence on, yet Gemini's final text for it was only "20 years", the end of the second. Two later runs (one with the first run's exact steps) kept all four sentences. A final that is only the last few words of a longer line already shown now keeps the shown line; since the loss did not happen again, that guard has not been seen at work. The v0.3.0 release `dmg` (built by the release workflow with the Developer ID secrets from `tools/macos-signing.ps1`): notarisation Accepted and stapled in the build log; on the same Mac, with the download quarantine flag set on the `dmg`, `codesign --verify --deep --strict` passed, `spctl` answered "accepted, source=Notarized Developer ID", the binary holds x86_64 and arm64, the entitlements include `com.apple.security.device.audio-input`, and the app opened with no Gatekeeper prompt. Not checked on a Mac: Apple silicon, in-app updates.

Not yet: a microphone heard end to end on Windows (see above), the signed Mac release, translation quality beyond single sentences (a blind comparison is planned), local vLLM (same OpenAI-compatible path as Ollama, never run), Apple on-device options and macOS system audio (ScreenCaptureKit).

## Checking a build

- `npm test` runs the script-format tests; `cargo test --lib` (in `src-tauri`) runs the Rust unit tests.
- Hardware and network checks are `#[ignore]`d: `cargo test --lib -- --ignored --nocapture loopback` (needs a speaker as default output), `_bad` (rejected keys on every cloud path), `live_models` (translates with every model whose key is in `.env.local`, with timings and cost), `gemini_real`, `openai_rt_real`.
- `scripts/e2e-listen.ps1` runs the whole listening chain against a settings folder of your choice.
- `npm run typecheck`.
- `npx tauri build --debug --no-bundle`, then `scripts/smoke-windows.ps1 -Exe src-tauri\target\debug\ownvoice-meet.exe -Out <folder>` launches the app in Demo mode, clicks through the windows with UI Automation and saves screenshots.

## Releasing

- CI (`.github/workflows/ci.yml`) runs on every push: typecheck and `npm test` on Linux, `cargo test --lib` and `tauri build --no-bundle` on Windows.
- A tag `v<version>` runs `.github/workflows/release.yml`: it checks the tag against `package.json`, `Cargo.toml` and `tauri.conf.json`, writes `THIRD_PARTY_LICENSES.txt` (`scripts/third-party-licenses.mjs`), and builds a **draft** release with the NSIS installer (per user) and a portable zip. Nothing is public until the draft is published by hand.
- `src-tauri/tauri.release.conf.json` adds the licence files to the installer. `src-tauri/tauri.updater.conf.json` adds the updater (public key, `latest.json` address) and the signed update files; the workflow merges it only when the `TAURI_SIGNING_PRIVATE_KEY` secret exists, and the app registers the updater plugin only when that config is present.
- Only an installed copy updates itself: the `install_kind` command reports `installed` when `uninstall.exe` sits next to the app (the NSIS installer puts it there), `portable` otherwise, `other` for debug builds. Settings checks only when the user presses Check for updates.
- The update key is made once by the maintainer with `tools/updater-key.ps1` (private key and password into the repository secrets, public key into `tauri.updater.conf.json`). Lose the key and installed copies can no longer update themselves.
- The updater reads `releases/latest/download/latest.json` and the portable check reads the GitHub API without signing in, so neither sees anything while the repository is private.
- A local dry run: `node scripts/third-party-licenses.mjs`, then `npx tauri build --bundles nsis --config src-tauri/tauri.release.conf.json`.

## Website

- `site/` is the static product site at https://ownvoice.chroniclecore.com/ (Traditional Chinese at `/`, English at `/en/`; share picture, sitemap, structured data for the app and the questions, `llms.txt`, 404 page; no web fonts, no analytics, no external requests except the download buttons asking GitHub for the latest release's files).
- It is served the way the studio's other sites are: a Cloudflare Worker that only serves static files, with the domain and certificate made by Cloudflare. The deploy configuration lives outside this repository; it copies `site/` plus `docs/media/demo.gif` and `docs/images/overview.png` into the files that go live, runs the studio's layout check, and deploys only what is committed.
- `scripts/site-og.ps1` renders the share picture (`site/media/og.png`, from `scripts/site-og.html`) and the icons; the English page has its own (`site/media/og-en.png`), and `site/media/share/` holds one-picture cards with a QR code for places where a link cannot be clicked, both drawn outside this repository; `tests/site.test.ts` checks the addresses, the share card and that each page's questions match its FAQ data.
