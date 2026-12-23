# baseview 0.4.2 with keys for the host, and Windows text, paint and scale fixes

This is baseview 0.4.2 from crates.io (via egui-baseview 0.9.0 and nice-plug-egui 0.6.0), used
through `[patch.crates-io]` in the plug-in's `Cargo.toml`. Carry these changes forward when
updating.

## Painting on Windows

- `src/platform/win/window.rs`, `WM_PAINT`: the window now validates its whole update region
  before drawing (`validate_window`, new in `src/wrappers/win32/window/handle.rs`, replacing
  `validate_rect`), as `BeginPaint` does. What is invalidated while drawing stays for the next
  WM_PAINT. Before, it validated only `GetUpdateRect`'s rectangle, after drawing. That rectangle is
  the region's bounding box clipped to what shows of the window, and when the window reaches past
  its parent, as a plug-in editor does when it grows before, or without, the host growing its own
  window, it can miss the region entirely: Windows reported (0,0,640,212) while `GetUpdateRgn`
  found nothing inside it. The region then never emptied, Windows sent WM_PAINT forever, and
  because WM_PAINT comes before WM_TIMER the redraw timer never fired: the editor stopped drawing
  and taking input while the host went on. Nuendo 14 did this when Options opened (S3-6); a test
  host that never resizes its parent shows it on Options and on a wide capture's growth.

The test is the editor host in `src/vst3_host.rs` (`count_paint`), which fails when WM_PAINT keeps
coming within one pump. It fails with baseview 0.4.2 as published and passes with this copy.

## Keys the window has no use for

As published, the message hook on Windows took every key message for baseview's windows out of the
host's queue. One click in the editor gives it the keyboard, and from then on the host's transport
and shortcut keys did nothing.

- `WindowContext::set_key_filter` (`src/context.rs`) names the keys the window has a use for. It is
  asked at each press, with the modifiers of that moment. The handler hears nothing of the others.
  Without a filter the handler's `EventStatus` decides. Not on X11.
- `src/key_owner.rs`: a key belongs to whoever got its press until it is released, on Windows and
  macOS. A Backspace held down would otherwise cancel something in the window and then delete
  something in the host.
- `src/platform/win/hook.rs`: a message without a use for the window stays in the host's message
  loop. If the host dispatches it to the window all the same, the window posts it to its parent
  (`post_key_to_parent` in `src/wrappers/win32/window/handle.rs`), as if that had the keyboard. The
  characters that the host's `TranslateMessage` makes of such a press are dropped, because the
  posted press makes them again for the parent.
- `src/lib.rs` re-exports `keyboard_types`, whose types the filter gets.

Tests: `src/key_owner.rs` (run with `-p baseview` from the plug-in's folder), and `key:…=host` and
`key:…=editor` in the editor host.

## Text on Windows

As published, a press that the message hook takes for the window never reaches `TranslateMessage`,
which the host's message loop would have called. The window made the letter from the keyboard layout
instead. An input method got no keys, so Chinese, Japanese and Korean could not be typed. Accents
that wait for their letter were lost, and Caps Lock did nothing.

- `translate` in `src/platform/win/hook.rs` makes that call for a press that the window keeps, while
  its key filter has a use for `NamedKey::Process`: it edits text then. `makes_text` in
  `src/platform/win/keyboard.rs` says for which presses. The text comes as `WM_CHAR`, which the
  window handled already. An input method's comes the same way, because the window leaves
  `WM_IME_…` to Windows.

Tests: `key:caps+a=editor`, `compose:…`, `ime:…` and `named:…` in the editor host. A real input
method works only in the window in front, so the host stands in for one.

## The scale of the display on Windows

- `src/platform/win/window_state.rs`: in a host that is per-monitor aware the first way, a window
  whose host suggests no scale is drawn at its display's, not at 100%. The host's scale comes first
  from the window's creation on.
- `src/platform/win/window.rs`: `WM_DPICHANGED_AFTERPARENT` keeps the window's size in logical
  pixels when the host's window moves to a display with another scale, and tells the host.
