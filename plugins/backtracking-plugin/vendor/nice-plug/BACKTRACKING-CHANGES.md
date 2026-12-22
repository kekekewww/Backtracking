# nice-plug 0.4.2 with surround buses, render mode and editor scale

Carry these changes forward when updating the vendored framework.

- In `src/wrapper/vst3/wrapper.rs`, each VST3 instance stores the host's exact input and output speaker masks alongside the selected layout. Match the declared buses by channel count, then replace all masks together. A rejected request leaves the previous layout available for activation and readback.
- Before negotiation, choose standard VST3 arrangements. Music surround uses side and back pairs for 7.1, then adds heights for larger Atmos buses. The defaults for 6, 8, 10, 12, 14 and 16 channels are `k51`, `k71Music`, `k71_2`, `k71_4`, `k71_6` and `k91_6`. The function `default_arrangement` lists all supported counts. A bus with no standard default returns `kResultFalse` until the host supplies a matching mask.
- In `src/speakers.rs`, `main_input_speaker_bits` exposes the main input mask as ordered bit positions during activation. The VST3 wrapper snapshots the layout and mask under the same lock, then releases it before calling the plug-in. A thread-local value scoped to that callback keeps concurrent instances independent and restores the outer value on return or unwind. The prelude exports the query for S3-3. This keeps the registry version of `nice-plug-core` and its activation trait compatible.
- `examples/surround_probe.rs` and `tests/surround.rs` exercise the COM factory, negotiation, readback and activation. The example also builds as a test DLL. The manifest drops the unused `approx` dev-dependency so Cargo can run these tests from the plug-in's locked workspace with `-p nice-plug`.

## S3-5 · Main output speakers during activation

The prelude now also exports `main_output_speaker_bits`. The VST3 wrapper snapshots both main arrangements under the layout lock and exposes them for the duration of activation, including when input and output have equal widths and different speakers. Each direction uses its negotiated arrangement or its own width's standard default. CLAP, standalone and absent main buses return `None` for the respective query.

## The mode of an offline render

`setupProcessing` in `src/wrapper/vst3/wrapper.rs` now builds the buffer configuration with the mode that the host just set. As published it used the mode of the call before, so the activation for an offline render said "realtime" and the one after it said "offline". `activation_sees_the_processing_mode_the_host_just_set` in `tests/surround.rs` fails without this.

## The editor's scale on Windows

A host makes room for the editor before that has a window, and from then on the editor is drawn at the scale of its display. As published, `setContentScaleFactor` was refused until a window was open, and a size request during `attached()` was dropped. Above 100% a host that measured first then cut the editor off.

- `src/editor_scale.rs`: `host_scale_factor` (in the prelude) names the scale the host asked for while `Editor::size()` runs, so that an editor can answer for it. `None` when the host named none.
- `src/wrapper/vst3/view.rs`: `setContentScaleFactor` keeps a scale named before `attached()`. At the end of `attached()`, and after a scale named later, the view asks the host for the editor's size if it gave the view another one. `attached()` no longer holds the lock on the editor while the host answers.
- `src/wrapper/clap/wrapper.rs`: `get_size` and `set_parent` do the same.

The test is the editor host in `src/vst3_host.rs` of the plug-in: `fits` with `S3_4B_DPI` and `S3_4B_SCALE` on a display above 100%.
