# Bake'n Rec: record a DJM's master on an iPhone

Bake'n Rec is the iPhone side of Bake'n Deck, on the [App Store](https://apps.apple.com/app/baken-deck/id6808813823) since 2026-11-29. It records the master of a DJM mixer over one USB cable. Its code is not in this repository; this page is its public reference, and the place to report on it is [#309](https://github.com/M-Igashi/baken/issues/309).

## What it does

- **Records the master as 24-bit WAV or FLAC**, at the sample rate the mixer delivers, exactly as the mixer sends it. There is no gain, no limiter, and no other processing in the app.
- **Shows the level** with a peak readout in dBFS and a clip count, so the headroom is set at the mixer.
- **Marks each track change** from the mixer's fader MIDI, with a Mark button for the ones you want to set by hand. Titles and artists can be typed in afterwards.
- **Writes a `.cue` sheet** with the markers next to the audio.
- **Keeps everything on the phone.** No account and no upload; nothing leaves the iPhone unless you share it.

It needs an iPhone with USB-C on iOS 17 or later and a data cable that fits the mixer (not a charge-only cable). English and Japanese.

## One purchase with Bake'n Deck for Mac

Bake'n Rec and [Bake'n Deck for Mac](https://baken.ravers.workers.dev/get?from=baken-readme) are one App Store purchase. If you already own the Mac app, get Bake'n Deck from the App Store on your iPhone under the same Apple Account and it downloads at no extra cost. On the iPhone the app is listed as Bake'n Deck.

## Checked on one mixer so far

The only mixer Bake'n Rec has been checked on is a **DJM-900NXS2**. This is how it connects there:

- The USB-A port in the SEND/RETURN section, the port for mobile devices, gives the iPhone audio and MIDI and charges it. The mixer's USB ports for a computer give an iPhone no audio.
- The Beat FX channel selector on MASTER, SEND/RETURN off. The recording is the master before the master level knob, and moving the selector changes what is recorded.
- MIDI on at the mixer, for the track markers.
- A mixer on older firmware reports a sample rate it does not deliver. The app writes the rate that really arrives and shows "Measured rate".

Every other mixer is unchecked: other DJM models such as the DJM-A9, DJM-V10, DJM-V5, DJM-750MK2, and DJM-450, and other brands' mixers with USB audio.

## Testers wanted: a free code for both apps

If you have a mixer other than the DJM-900NXS2 and run the checklist in [#309](https://github.com/M-Igashi/baken/issues/309) (sections A to C: connection, audio, track markers), you get a promo code that covers **Bake'n Rec on the iPhone and Bake'n Deck for Mac**. A report that your mixer gives the iPhone no audio counts just as much, because it tells everyone else with that mixer before they buy. How to ask, and how the code is sent, is in the issue.
