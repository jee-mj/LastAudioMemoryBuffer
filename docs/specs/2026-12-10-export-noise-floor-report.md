# Export noise-floor reporting

Status: implementation design for [issue #2](https://github.com/jee-mj/LastAudioMemoryBuffer/issues/2).

## Purpose and scope

A disconnected percussion input can still produce finite, nonzero samples.
LAMB's existing exact-zero gate intentionally answers a different question.
An opt-in report identifies finished percussion WAVs whose measurements are
consistent with a low noise floor, without deciding whether the audio is useful.

The feature does not change capture, channel policy, file publication, recovery,
cursor advancement, or loss accounting. It does not skip, rename, or delete
recordings. A candidate is not evidence that the input was disconnected or that
an unusually quiet performance was absent.

## Entry points

- `lamb exports scan --root PATH` writes JSON Lines to stdout. This is an
  offline scan of an archive of finalized exports. Stop any writes to the
  selected tree first. The scanner does not open a daemon socket or recover
  in-progress exports; it skips dot-prefixed entries, `tmp`, and symlinks.
- `lamb dump --socket PATH --scan-noise-floor` and
  `lamb recall --socket PATH --scan-noise-floor` write an opt-in JSON Lines
  report to stderr. The client measures only paths from a validated successful
  written outcome, after the export response has been received. Normal stdout
  and export success are unchanged. No-new-audio, skipped, and failed exports
  do not produce candidate results. With the flag absent, no scan is run.

The scanner runs in the client, outside the capture callback and export
transaction. Its data source is the published WAV, not the ring buffer,
a staged file, or a partially received export response. An analysis failure
cannot undo a published export or turn it into an export failure.

## Measurements and decisions

The scope is canonical `percL` and `percR` names: simple exports such as
`percL.wav`, split exports such as `percR-part001.wav`, and the flat detailed
form such as
`lamb-20260101T120000-percL-48000Hz-000000000-000048000-part001.wav`.
A terminal `_del` before `.wav` is recognized so marked historical files
remain reportable. A split part is measured independently; a report about one
part never implies the whole take qualifies.

Read the entire encoded audio payload and measure each channel independently
without downmix, gain, or normalization. Normalize signed PCM by its encoding's
full-scale denominator and use decoded finite samples for peak and RMS:

- Peak: `max(abs(sample))`.
- Full-file RMS: `sqrt(sum(sample²) / sample_count)`.
- dBFS for either nonzero amplitude: `20 * log10(amplitude)`.

A nonempty, nonzero file qualifies as a noise-floor candidate only when peak
is **at or below −95 dBFS** and full-file RMS is **at or below −105 dBFS**.
Compare unrounded measurements. Any sample above the peak limit vetoes the
candidate, even if it occurs in the last frame. Report exact digital zero
separately rather than calling it a noise-floor candidate. Empty, truncated,
unreadable, unsupported, changing, and nonfinite input is unknown, never a
candidate.

Match left and right by the canonical export identity, including split part
and source frame range where present. Both mates must independently report either a noise-floor candidate or exact
zero, with matching sample rate, channel count, and frame count, before the
pair is listed for review. If a mate is missing, non-candidate, unknown, or
ambiguous, hold the pair. Report per-file
measurements and pairing separately so a finding on one side never implies
the other side is quiet.

The initial decoder scope is classic RIFF/WAVE with signed PCM16, PCM24, or
PCM32, or IEEE float32. Report unsupported encodings as unknown. In signed
PCM16, the smallest nonzero decoded amplitude is about −90.31 dBFS, so
nonzero PCM16 cannot qualify at a −95 dBFS peak limit. Use PCM24 or float
fixtures for sub-threshold audio.

## Report format

Version 1 JSON Lines records are identified by `kind`: `file` (measurements
or an explanation), `pair` (`review` or `hold`), `scan_error` (a path that
could not be inventoried), and `summary` (limits, counts, and `complete`).
Historical paths are relative to the archive; post-export paths are from the
written outcome. Exact zero has null dBFS values. An incomplete historical
report exits unsuccessfully, while an incomplete post-export report leaves the
successful export result unchanged. Reports are for human review, not a deletion list.

## Verification

Use synthetic WAVs and a test socket, not a live capture daemon or personal
recordings. Cover at least:

| Case | Expected behavior |
| --- | --- |
| Nonzero percussion floor below both limits | Candidate, independently for each side |
| Exact digital zero | Distinct zero verdict |
| One above-limit sample, including as the final frame | No candidate despite low full-file RMS |
| Sustained audio below the peak ceiling but above the RMS ceiling | No candidate |
| Only one mate present, or one active/invalid mate | Hold the pair |
| Truncated, empty, unsupported, or nonfinite audio | Unknown; never marked quiet |
| Simple, split, flat detailed, and previously marked names | Recognized without reporting unrelated instruments as percussion |
| Dry run over a historical directory | No daemon required; exported filenames and samples unchanged |
| Successful, skipped, and failed socket responses | Only a validated successful written reply is scanned; normal output and result remain intact |
