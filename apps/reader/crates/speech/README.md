# Voice downloads

Alba remains bundled. `data/voices.json` lists optional Piper voice models.
The reader filters these entries by the book language. Each row shows the voice
name, accent, and gender. Missing models have a download button on the right.

Downloads run on a background worker. The worker streams the archive to a local
file, checks the pinned size and SHA-256, extracts regular files into a temporary
directory, and publishes the complete directory. Failed downloads preserve an
existing installation. The app loads one selected model at a time.

Desktop downloads use the application data directory under
`bokheim/tts/downloads/<id>/<version>`. Android uses its private non-backup directory.
Installed models work offline. Voice selection is stored per language.

## Add a voice

1. Check the voice license and record the required credits.
2. Save the original model, its Piper configuration, model card, and a
   `source.json` file with fixed download URLs and SHA-256 values.
3. Add a catalogue entry. Specify the model filename, accent, gender,
   pronunciation language, runtime requirement, and archive size limits.
4. Build the matching eSpeak data from the pinned source in
   `source-dependencies.json`, with tests disabled.
5. Run `prepare_download.py --help`. Use the pinned Python package versions in
   `native-source.json`. The script preserves trained weights and precision,
   applies the decoder transformation, exports ORT, and includes the required
   data, licenses, and source records.
6. Check speech generation, audio differences, memory use, and compatibility
   with the required operators of each supported runtime.
7. Publish the model archive, matching pronunciation-data sources, preparation
   scripts, rebuild instructions, and checksums as a GitHub release. Use a voice
   tag such as `voices-alma-v1` and `--latest=false` to keep app updates separate.
8. Set the exact public URL, archive size, and SHA-256 in the catalogue. Keep
   published versions unchanged; create a new version for each update.

The voice picker has one Voice licenses page. Keep license notices in the model
archive and runtime package as well. A model license does not replace the
licenses for runtime code or pronunciation data.
