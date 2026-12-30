# Silent Dictation

A prototype for recognizing a small vocabulary from headset motion.

## Linux with Sony head tracking

Build the native [CPUI](https://crates.io/crates/cpui) app with Rust 1.89 or later. Use a Wayland or X11 desktop. Spoken takes need FFmpeg with PulseAudio input, `pactl`, and a built-in or USB microphone. In-app playback uses `paplay`. PipeWire with `pipewire-pulse` works as a PulseAudio server.

1. Pair and connect your WH-1000XM6 over Bluetooth.
2. Install the udev rule so your active desktop user can open its head-tracker interface. Do not run the app as root.

   ```sh
   sudo install -m 644 packaging/71-silent-dictation.rules /etc/udev/rules.d/
   sudo udevadm control --reload-rules
   ```

3. Disconnect and reconnect the headphones to apply the rule. Then run:

   ```sh
   cargo run --locked --release -- --probe
   cargo run --locked --release
   ```

The probe prints live-stream sample counts and peak motion over five seconds. Move your head during the probe. The app finds Sony head trackers automatically. Use `--device /dev/hidrawN` to pick a specific interface. Exit the OpenTrack tracker before running Silent Dictation so both apps do not configure the same headset.

The **Live motion** panel shows three seconds of angular rate. The app reads the Android Head Tracker v1 HID reports using the protocol documented by [SonyTrackerLinux](https://github.com/kdani3/SonyTrackerLinux). It derives angular rate from orientation and uses no acceleration or OpenTrack network stream. Train new models on Linux; the AirPods dataset and the Sony dataset are not interchangeable.

Press **Space** to start or save a take. Press **Esc** to cancel. Start with a spoken take and then mouth the same phrase silently. Record the idle and head-movement controls in **Collect**. Choose **Train models** after completing pairs for at least two phrases. **Try it** uses the combined model. **Evaluate** requires models for all six phrases and compares their predictions with the spoken-only model.

Open **Microphone** to choose a built-in or USB input. The choice is saved with the dataset. **Automatic** uses your system input if it is built-in or USB, or picks another local input if your default is Bluetooth. `SILENT_DICTATION_MICROPHONE` can supply a source name for Automatic. The app does not change your system defaults or activate the headset microphone.

The **Review** card shows a saved spoken take. Choose **Play spoken take** to listen on your current audio output. Choose **Redo spoken** or **Redo silent**, then **Record replacement**. Canceling leaves the original in use. A successful replacement keeps the old recording on disk.

Linux recordings stay under `$XDG_DATA_HOME/silent-dictation`, or `~/.local/share/silent-dictation` when `XDG_DATA_HOME` is unset. Use `--data-dir PATH` to pick a different location. Spoken takes save mono 16-bit, 16 kHz WAV files. Other modes never open the microphone. To enable local transcripts, supply a Linux Cactus Python environment and weights with `SILENT_DICTATION_WHISTLE_PYTHON` and `SILENT_DICTATION_WHISTLE_WEIGHTS`. The app can record and train without Whistle.

## macOS with AirPods

The original Swift app requires macOS 14 or later. It keeps the dataset and models under `~/Library/Application Support/Silent Dictation/`.

### Run

```sh
./scripts/build.sh
open "dist/Silent Dictation.app"
```

Wear your AirPods, connect them to the Mac, and select them as sound output. The app enables recording after it receives a live motion stream and shows the observed sample rate. Allow Motion & Fitness access if macOS asks. The first spoken take also needs microphone access. After granting it, press Space again when you are ready. Spoken takes use the Mac’s default input from Sound settings.

The **Live motion** sidebar shows the last three seconds of rotation rate and user acceleration on the X, Y, and Z axes. The sidebar button in the header toggles it. The plots update whenever motion is streaming, including between takes.

## Collect, train, and evaluate

- Press **Space** to start and **Space** again to stop. **Esc** cancels the current take. Say the phrase once, then mouth the same phrase silently on the next take. The app advances after completing the pair.
- The six phrases are editable. Each starts with five pair slots. Changing a phrase gives that phrase a fresh set of slots and retains the earlier recordings in the archive. Review a completed pair from the sidebar or **Review last pair** and choose **Redo spoken** or **Redo silent**.
- Review the Whistle transcript after each spoken take. The displayed phrase is the label. Silent takes and controls never open the microphone. The four training controls include two idle and two ordinary head-movement takes.
- **Train** fits two motion-only template classifiers. One uses the spoken examples and the other adds their paired silent examples, giving silent examples more weight. Both compare time-normalized motion shapes with banded dynamic time warping and use the recorded controls to filter idle and head motion. The app automatically retrains a current model from existing takes when upgrading from the original classifier.
- **Try it** runs a fresh silent take through the combined model. Weak matches appear as **Best guess**, with a second phrase if it scored closely. **Evaluate** saves a shuffled round with two fresh silent takes per phrase and four controls. Both models score the same trials. Results include phrase accuracy, controls rejected, and confusions. Evaluation and practice recordings stay outside training.

Recordings include the original Core Motion timestamps and rotation rate (rad/s) and user acceleration (g) on all three axes. Spoken captures also store mono 16-bit, 16 kHz WAV files and the host uptime when audio recording started. Phase labels, pair slots, superseded takes, transcripts, sample rates, and evaluation results are in `dataset.json`. Use **Local recordings** to find them. The app resumes incomplete pairs and evaluation rounds after relaunch.

## Local Whistle

The app uses the installed Memo Agent Python runtime and local `whistle.cact` weights through the Cactus Whistle file API. It does not launch Memo Agent or write to its files. The defaults look under `~/dev/memo-agent/state/`. For another local installation, set `SILENT_DICTATION_WHISTLE_PYTHON` and `SILENT_DICTATION_WHISTLE_WEIGHTS` when launching.

```sh
swift test -c release
```
