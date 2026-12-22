# Backtracking add-on contract, version 1

An add-on is a separate program that Backtracking starts and talks to. Backtracking never loads
add-on code into its own process. This page is everything an add-on author needs: the package, how
the program is started and stopped, the messages, and how audio reaches Backtracking.

An add-on can be written in any language. Rust authors can use the `backtracking-addon` crate
(`crates/backtracking-addon`), which implements the manifest and the messages below, and
`backtracking-core` for the audio stream. `crates/backtracking-addon/examples/test_tone.rs` is a
complete add-on in one file.

Status: contract 1 is implemented by the Windows and macOS desktop apps.

## 1. What an add-on can do

An add-on declares **capabilities** in its manifest. Backtracking shows them to the user before
installing and offers nothing else to the add-on.

| Capability | What it allows |
| --- | --- |
| `source` | Provide audio sources that appear in Backtracking's source list, each with a list of formats and one or more groups of labelled channels. |
| `open-files` | Register file types. Backtracking shows an "Open file" button and passes the chosen path to the add-on. |
| `settings` | Declare settings. Backtracking draws them, stores the values and sends changes. |
| `actions` | Declare named buttons. Backtracking shows them and tells the add-on when one is pressed. |
| `clips` | Be told the paths of every clip Backtracking exports. |
| `appearance` | Offer colors and a few drawing values that the user can choose to apply. |
| `control` | Drive Backtracking once the user allows it on the Add-ons page: read its state, start, pause and clear capture, select, zoom, save files, play the selection, and add or remove sources (section 4.4). |

An add-on runs with the user's own permissions and is not sandboxed. The capabilities describe
what Backtracking does for the add-on, not what the program is able to do on the computer. The
install screen says so.

## 2. Package

A package is a ZIP file with the extension `.btaddon`. `addon.json` is at its root.

```json
{
  "contract": 1,
  "id": "com.example.test-tone",
  "name": "Test tone",
  "version": "0.1.0",
  "author": "Example",
  "description": "Plays a sine wave as a Backtracking source.",
  "homepage": "https://example.com/test-tone",
  "license": "MIT",
  "capabilities": ["source", "settings", "actions"],
  "run": {
    "windows-x86_64": { "program": "bin/test-tone.exe", "args": [] }
  }
}
```

| Field | Rule |
| --- | --- |
| `contract` | Required. `1`. A package with a higher number than the app supports is refused. |
| `id` | Required. Lower-case letters, digits, `.` and `-`; starts and ends with a letter or digit; at most 64 characters. Reverse-domain form is recommended. It names the install folder and must stay the same across versions. |
| `name`, `version`, `author`, `description` | Required. Plain text without control characters. `name` and `author` at most 80 characters, `version` at most 32, `description` at most 400. `name` and `version` must not be empty. |
| `homepage`, `license` | Optional. `homepage` must start with `https://`. |
| `capabilities` | Required. A list of the names in section 1. A name this version of Backtracking does not know makes the package invalid, with a message that a newer Backtracking is needed. |
| `optional_capabilities` | Optional. Names of capabilities the add-on can do without. Those this version of Backtracking knows count as if they were in `capabilities`; the others are ignored, so the add-on installs without them. `welcome` tells the add-on which ones it has (section 4.1). Versions up to 0.2.2 ignore the whole list, and refuse a package that has `open-files` only here. |
| `open_files` | Required when `open-files` is declared, otherwise absent: `{ "description": "Audio files", "extensions": ["wav"] }`. `extensions` has 1 to 32 entries of 1 to 12 lower-case letters or digits, without the dot. |
| `run` | Required. Keys are `windows-x86_64`, `windows-aarch64`, `macos-aarch64`, `macos-x86_64`, `linux-x86_64`. A package without an entry for the running platform is refused with a message that says so. |
| `run.*.program` | A relative path inside the package (see the path rules below). The file must exist in the package. |
| `run.*.args` | Optional list of strings passed to the program. |

Every length in this document counts Unicode characters (scalar values), not bytes.

Paths, for `program` and for every entry in the package: `/` separators; no `..`, `.` or empty
component; no drive, root, backslash or colon; no name Windows cannot hold (control characters,
`< > " | ? *`, a trailing dot or space, device names such as `CON` or `COM1`); no two entries
that differ only by letter case. An `id` that is a Windows device name is refused for the same
reason.

The ZIP uses UTF-8 entry names, stored or deflate compression, and no encryption. Limits: at most
4096 entries (folders count), at most 512 MiB unpacked, no symbolic links or other special
entries. A package that breaks a rule is refused and nothing is written.

Installing unpacks the package to `<data>/addons/<id>/`, replacing an earlier version of the same
`id`; if installing fails, the earlier version stays. `<data>` is `%LOCALAPPDATA%\Backtracking` on
Windows and `~/Library/Application Support/Backtracking` on macOS. Removing an add-on deletes that
folder.
The add-on's own files go in `<data>/addon-data/<id>/`, which survives updates and is deleted only
when the user removes the add-on and chooses to delete its data.

An add-on you are working on need not be packed. Drop its folder, or the `addon.json` in it, on a
Backtracking window, or choose the `addon.json` with "Install from file…". Backtracking packs the
folder itself, so everything in it is installed, the rules above apply, and the program of every
platform in `run` has to be there. It installs a copy: do it again after a change. The settings and
the data are kept.

## 3. Starting and stopping

Backtracking starts an enabled add-on's program when the app starts, and when the user enables it.
The working directory is the install folder. Three environment variables are set:

| Variable | Value |
| --- | --- |
| `BACKTRACKING_ADDON_PORT` | The TCP port on `127.0.0.1` to connect to. |
| `BACKTRACKING_ADDON_TOKEN` | A random token for this run. Send it in `hello`. It is accepted once. |
| `BACKTRACKING_ADDON_DATA` | The add-on's writable data folder. It exists. |

The program has no console window, and nothing arrives on its standard input. It must connect and
send `hello` within 10 seconds, or Backtracking ends it and starts it again. After the third time
within 60 seconds it stays stopped and is shown as "Not responding".

**The log.** What the program writes to its standard output and standard error goes to the file
`<data>/addon-logs/<id>.log`. Backtracking adds lines of its own, which start with `---`: when the
program was started, when it connected, why a connection was refused, and the code it ended with.
The user opens the file with "Open log" on the Add-ons page, once the program has printed something
or a run went wrong. Do not print the token or anything else that is secret. Many languages hold
back what a program prints when nobody watches it, so flush it, or run Python with `-u`. Each start
of Backtracking begins a new log, and one that gets longer than 1 MiB starts over; the one before
is kept as `<id>_old.log`. Both are deleted with the add-on.

To stop an add-on, Backtracking sends `quit`, waits up to 2 seconds for the process to exit, then
ends it. All add-on processes are ended when Backtracking exits, also if Backtracking crashes. An
add-on that loses its connection must exit.

If the program exits by itself, Backtracking restarts it. After 3 exits within 60 seconds it stays
stopped and the Add-ons page shows the reason.

## 4. Messages

The add-on opens one TCP connection to `127.0.0.1:<BACKTRACKING_ADDON_PORT>`. Each message is one
JSON object on one line, UTF-8, ended by `\n`, at most 65 536 bytes including the `\n`. Every
message has a `type`.
Both sides ignore message types and fields they do not know, so later contract versions can add
them. A few values can get company as well. Backtracking leaves out a setting whose `kind` it does
not know, reads an unknown `level` of a `message` as `info`, and an unknown `state` of a
`transport` as `stopped`. Versions up to 0.2.2 stop the add-on instead.

There are no request numbers, except in the requests of the `control` capability (section 4.4).
The add-on reports its state with `describe`; when something the host asked for changes that state,
the add-on sends `describe` again. When it cannot do what was asked, it sends `message` with level
`error`.

### 4.1 Handshake

Add-on to host, first line:

```json
{"type":"hello","contract":1,"token":"3f9c…","id":"com.example.test-tone","version":"0.1.0"}
```

Host to add-on:

```json
{"type":"welcome","contract":1,"app":"Backtracking","app_version":"0.3.0","settings":{"level":"-12"},
 "language":"zh-Hant","capabilities":["source","settings","actions"]}
```

`settings` holds the stored value of every setting the user has changed; a missing key means the
default. `language` is the language of Backtracking's windows, `en` or `zh-Hant` (Traditional
Chinese) so far. Backtracking shows the names, labels and messages of an add-on as they are, so
send them in that language if you can, and in English for one you do not have. `capabilities` lists
what the add-on may use: those of its manifest, and the optional ones that this Backtracking knows.
Versions up to 0.2.2 send neither: their windows are in English, and the add-on has everything in
its `capabilities` and nothing that is only in `optional_capabilities`.

If the token, id or contract number is wrong the host answers
`{"type":"rejected","reason":"…"}` and closes the connection.

### 4.2 Add-on to host

**`describe`** replaces the add-on's lists of sources, settings and actions. Send it after
`welcome` and again whenever any of those lists changes. Omitted lists count as empty.

```json
{"type":"describe",
 "sources":[{
   "id":"main",
   "name":"Test tone",
   "sender":"1a2b-3c4d-0",
   "formats":[{"id":"stereo","label":"Stereo"},{"id":"5.1","label":"5.1"}],
   "format":"5.1",
   "groups":[{"id":"channels","label":"Channels","channels":["L","R","C","LFE","Ls","Rs"]}],
   "transport":{"state":"playing","position":12.5,"duration":60.0}
 }],
 "settings":[
   {"key":"level","label":"Level","kind":"choice","default":"-12",
    "options":[{"value":"-12","label":"-12 dB"},{"value":"-6","label":"-6 dB"}],
    "help":"How loud the tone is."},
   {"key":"mute","label":"Mute","kind":"toggle","default":false},
   {"key":"frequency","label":"Frequency (Hz)","kind":"number","default":440,"min":20,"max":20000,"step":1},
   {"key":"title","label":"Title","kind":"text","default":""}
 ],
 "actions":[{"id":"restart","label":"Restart"}]}
```

Sources (capability `source`):

| Field | Meaning |
| --- | --- |
| `id` | Stable within the add-on. Up to 64 characters of letters, digits, `.`, `-`, `_`. |
| `name` | Shown in the source list. Up to 120 characters. |
| `sender` | The id of the Sender endpoint that carries this source's audio (section 5). |
| `formats` | The formats the user can choose for this source, in display order. 1 to 32 entries. `label` is what the user sees, up to 40 characters. |
| `format` | The `id` of the format now in use. |
| `groups` | What the audio stream contains now: one or more groups of channels, in stream order. The channel counts of all groups add up to the Sender's channel count. Backtracking stacks one waveform per channel of the group on show and lets the user switch groups. Labels are up to 24 characters. A source without `groups` is treated as one group named "Channels" with numbered channels. |
| `transport` | Optional. Present when the source plays something with a position. `state` is `playing`, `paused` or `stopped`. `position` and `duration` are seconds; `duration` may be absent for an endless source. |

Each entry in `groups`:

| Field | Meaning |
| --- | --- |
| `id` | Stable within this source. |
| `label` | The group name shown by the host, up to 24 characters. |
| `channels` | Channel labels in stream order, up to 24 characters each. A group must have at least one channel. |
| `positioned` | Optional boolean, default `false`. With `true`, the add-on sends `positions` for this group's channels. |

**Channel labels and where they are heard.** Backtracking shows a label as it is. It also reads
it as a speaker name, to fold a group down to its L/R rows and to place each channel around the
listener in binaural preview and export. Case and spaces around the name do not matter.

| Speaker | Labels | Placed at |
| --- | --- | --- |
| Front left, right | `FL` `FR`, `L` `R`, `Left` `Right` | 30° left and right (60° when the group also has `FLc` `FRc`) |
| Front centre | `FC`, `C`, `Center`, `Centre` | straight ahead |
| Low frequency | `LFE`, `LFE1`, `LFE2` | no place: both ears, quieter |
| Side surround | `Ls` `Rs`, `Lss` `Rss`, `SL` `SR` | 110° (90° when the group also has a back pair) |
| Back | `Lb` `Rb`, `Lrs` `Rrs`, `Lsr` `Rsr`, `BL` `BR` | 135° |
| Wide | `Lw` `Rw` | 60° |
| Front centre pair | `FLc` `FRc`, `Lc` `Rc` | 30° |
| Back centre | `BC`, `Cs` | behind |
| Top front | `TFL` `TFR`, `Ltf` `Rtf`, `Lfh` `Rfh` | 45° to the side, 45° up |
| Top middle | `Ltm` `Rtm`, `Lts` `Rts`, `TSL` `TSR` | 90° to the side, 60° up |
| Top back | `TBL` `TBR`, `Ltr` `Rtr`, `Ltb` `Rtb`, `Lrh` `Rrh` | 135° to the side, 45° up |

The 22.2 names of ITU-R BS.2051 system H (`SiL`, `TpFL`, `TpC`, `BtFC` and the others) are known
as well. A label Backtracking does not know has no place: the channel is heard equally in both
ears and feeds both L/R rows. Channels of a `positioned` group take their place from `positions`
instead, whatever their labels.

Settings (capability `settings`): `kind` is `toggle` (boolean), `choice` (one of `options`, a
string), `number` (with `min` ≤ `default` ≤ `max` and a `step` above zero, which is how far one
click moves the value) or `text` (up to 200 characters). `key` is 1 to 40 characters of lower-case
letters, digits and `_`. Up to 32 settings. `help` is optional, up to 200 characters.

Backtracking keeps the values. `describe` carries only defaults; the add-on learns the stored
values from `welcome` and every later change from `set_setting`, and does not report them back.

Actions (capability `actions`): up to 16, `label` up to 40 characters.

**`transport`** updates one source's position without resending everything. At most 4 per second.
The host ignores updates for unknown sources and sources whose latest `describe` did not declare
`transport`.

```json
{"type":"transport","source":"main","state":"playing","position":13.0,"duration":60.0}
```

**`positions`** gives the places of a source's positioned channels at one moment of its audio.

```json
{"type":"positions","source":"main","time":8123456789012,
 "channels":[{"channel":12,"x":-0.5,"y":0.8,"z":0.0,"size":0.0,"gain":1.0}]}
```

| Field | Meaning |
| --- | --- |
| `source` | The source id from `describe`. |
| `time` | Nanoseconds on the clock of the Sender packets (section 5): the moment in the audio at which these positions hold. It may lie up to 5 seconds in the future. |
| `channels` | Every positioned channel whose position is known, at most 64 entries. This is the full state, not a list of differences. |
| `channel` | Zero-based index into the Sender stream, counted across groups. Must lie in a group with `positioned: true`. |
| `x`, `y`, `z` | The listener is at 0, 0, 0. `x` runs from -1 (left wall) to 1 (right wall), `y` from -1 (back wall) to 1 (front wall), and `z` from -1 (floor) to 1 (ceiling); 0 is ear level. |
| `size` | Optional, 0 to 1, default 0 (a point). Stored, not used by the renderer yet. |
| `gain` | Optional linear level, default 1. The add-on has **not** already applied it to the audio. For rendering and exported positions, the host clamps gain to 0 through 4 (+12 dB). |

Send one when anything changes, at most 50 per second per source, and at least one per second
while the source plays. The host thins faster updates without stopping the add-on. A channel's
position moves in a straight line from one update to the next. Before its first update it has no
position.

The host ignores messages for unknown sources or more than 5 seconds in the future. It drops
entries outside a positioned group or with any number that is not finite, clamps `x`, `y`, `z`
to -1 through 1, and clamps `size` to 0 through 1. These do not stop the add-on.
JSON has no NaN or Infinity, so a line that contains them is not JSON and closes the
connection like any other. Python's `json.dumps` writes them unless `allow_nan=False`; send
`null` for a value you do not know, and that entry is dropped.

Positions belong to the audio at `time`. Seeking, pausing and format changes need nothing
special: stamp positions with the time that audio is heard. Rust authors can call
`Client::send_positions(source, time, channels)` with `ChannelPosition` entries. The example's
`objects` format shows a stereo group followed by two positioned objects, so their stream
indices are 2 and 3.

**`appearance`** offers a set of drawing values with the `appearance` capability.
Backtracking draws the app. An appearance can change only the drawing values listed here.
Backtracking controls capture, selection, export, files, shortcuts, layout, text content and
status indicators.

Appearance is off until the user chooses an add-on in Options > Appearance. The user can choose
at most one add-on's appearance. Backtracking uses its own look when the user turns the appearance
off or the chosen add-on has no offer.

```json
{"type":"appearance",
 "colors":{"waveform":"#67e7b5","border":"#ffffff80"},
 "numbers":{"border_width":2},
 "rows":{"LFE":"#ff8800","Ltf":"#88ccff"},
 "spectrum":[{"color":"#ff8c3c","position":0},{"color":"#f0dc5a","position":0.45},
             {"color":"#6ec8ff","position":1}]}
```

Each message replaces the add-on's entire offer. Every member is optional and missing entries use
the app's own look. Send `{"type":"appearance"}`, or empty maps and an empty `spectrum`, to clear
the offer. Backtracking keeps the offer in memory while the add-on is running and clears it when
the add-on stops.

`colors` values are `#rrggbb` (opaque) or `#rrggbbaa` (with alpha). Hex digits may be
upper- or lower-case.

| Color name | What it colors |
| --- | --- |
| `waveform` | The waveform. |
| `waveform_selected` | The selected part of the waveform. |
| `plot_background` | The background behind the waveform. |
| `center_line` | The center line of a waveform row. |
| `border` | The border around the plot. |
| `lane_divider` | The divider between lanes. |
| `bar_line` | The line marking a musical bar. |
| `second_line` | The line marking a second. |
| `row_label` | The channel label text. |
| `flag` | The flag in the plot. |
| `playhead` | The playhead line. |
| `panel_background` | The panel background. |
| `chip_background` | The background of a chip. |
| `chip_text` | The text of a chip. |
| `chip_current` | The current chip's highlight. |
| `scroll_thumb` | The scrollbar thumb. |
| `preview_highlight` | The highlight under the rows a drag-out would take. |

Backtracking clamps `numbers` to these inclusive ranges and drops values that are not finite.

| Number name | Range | Meaning |
| --- | --- | --- |
| `border_width` | 0 to 8 | Width of the plot border. |
| `corner_radius` | 0 to 16 | Radius of rounded corners. |
| `waveform_stroke_scale` | 0.5 to 3 | Multiplier for the waveform stroke width. |
| `waveform_fill_opacity` | 0 to 1 | Opacity of the waveform fill. |

`panel_background` and `corner_radius` apply only in the full window. `border` and `border_width`
apply only when the user shows a border. The user's own border color takes precedence over the
look's. While the look is on, a `border_width` it supplies replaces the user's width when
drawing the border. The window keeps its size. Backtracking uses the user's transparency
setting for `plot_background` and `panel_background` and ignores the alpha in those two colors.

`rows` gives waveform colors by channel label. Use the source's channel labels, each 1 to 24
characters. Row colors have the same format as `colors`. Backtracking keeps up to 64 valid
entries and drops the rest.

`spectrum` gives the colors for Waveform color: By frequency. It is a list of 2 to 8 stops,
lowest frequencies first. Each stop has a `color`, in the same format as `colors`, and a
`position` from 0 (the lowest frequencies) to 1 (the highest). Positions must not decrease. Two
stops at one position make a hard edge, where the later stop's color starts. Each moment of the
waveform mixes the colors by how much of its sound is low or high. Backtracking draws the stops
opaque and ignores their alpha. Fields of a stop that Backtracking does not know are ignored.

Backtracking keeps or drops `spectrum` as a whole, because a gradient missing a stop is not
the one its author meant. It drops the list, and keeps the rest of the message, when it has
fewer than 2 or more than 8 stops, when a stop has no valid `color`, or when a `position` is
missing, not a number, outside 0 to 1 or lower than the one before it. An empty list is the
same as leaving `spectrum` out. A `spectrum` that is not a list makes Backtracking ignore the
message, like a map in the wrong form.

The offer never turns coloring by frequency on or off; only the user does. While it is on,
Backtracking draws with the user's own gradient if they have made one, else the chosen look's
`spectrum`, else its own red-to-blue gradient. Options shows the user where the colors come
from. Editing a stop there starts the user's own gradient from the look's stops, and Reset goes
back to the look's.

Backtracking checks legibility using WCAG 2 contrast, measured after drawing a color over what
is behind it. Where the rules below call for contrast, graphics need at least 2.0 and text needs
at least 3.0. Where alpha is checked, the minimum is 102 of 255. Two drawn colors are apart if
at least one red, green or blue channel differs by 80 or more. The distance from a status mark
is the sum of the absolute red, green and blue differences and must be at least 90.

Backtracking checks plot colors on both the plot background and the panel background. When the
look leaves out `panel_background`, Backtracking uses the window's own dark panel. In the full
window the plot sits on the panel when the user's transparency is above 0.

- `plot_background` must stay at least 90 away from every capture status mark.
- `panel_background` must stay at least 90 away from every status light and give the window's
  text a contrast of at least 3.0.
- `waveform`, `flag` and `playhead` need alpha of at least 102 and contrast of at least 2.0
  on both backgrounds.
- `waveform_selected` has the same alpha and contrast requirements and must be apart from
  the waveform on both backgrounds.
- Each row color has the same alpha and contrast requirements and must be apart from the
  selection on both backgrounds.
- Each `spectrum` stop needs contrast of at least 2.0 on both backgrounds. A stop that fails
  is drawn in Backtracking's own gradient's color at its position, and the other stops are
  kept. The user's own stops are checked the same way.
- `row_label` needs contrast of at least 3.0 on both backgrounds. `chip_text` needs contrast
  of at least 3.0 on `chip_background` drawn over each of those backgrounds.
- White text needs contrast of at least 3.0 on `chip_background` and on `chip_current`
  drawn over `chip_background`, on both backgrounds. The current chip must also be apart
  from `chip_background` on both backgrounds.
- `preview_highlight` needs alpha of at least 102 and must be apart from the waveform on
  both backgrounds.
- `lane_divider` and `scroll_thumb` need alpha of at least 102 and contrast of at least 2.0
  on both backgrounds. The thumb is checked in both its normal and active states.
- Backtracking skips legibility checks on `center_line`, `bar_line`, `second_line` and `border`.

When a pair fails, Backtracking ignores the value the look set for what is drawn on top. If the
look set only what is behind it, Backtracking ignores that value. It falls back to its own value,
checks again and keeps the rest of the look.

Backtracking drops unknown color and number names and individual invalid entries of the maps.
A message with a map supplied in the wrong form is ignored. Backtracking applies at most 10
appearance updates per add-on in any rolling second. If more arrive, it keeps the newest waiting
update and applies it as soon as the rate limit allows. Backtracking ignores messages from
add-ons without the capability. Rust add-ons can use `Client::send_appearance(&appearance)`,
which returns an error if called faster than the limit or with a `spectrum` that Backtracking
would drop.

**`message`** shows one line next to the add-on on the Add-ons page, replacing the previous one.
`level` is `info`, `warning` or `error`; `text` is up to 300 characters. An empty `text` clears it.
The host replaces control characters in `text`, including newlines and tabs, with spaces before
showing it. They do not stop the add-on.

```json
{"type":"message","level":"error","text":"This file has no object audio."}
```

### 4.3 Host to add-on

| Message | Sent when | Fields |
| --- | --- | --- |
| `set_setting` | The user changes a setting. | `key`, `value` |
| `run_action` | The user presses an action button. | `id` |
| `open_file` | The user picks a file of a registered type (`open-files`). | `path` (absolute) |
| `select_format` | The user picks a format for a source. | `source`, `format` |
| `transport` | The user presses play, pause or stop, or moves the position. | `source`, `command` (`play`, `pause`, `stop`, `seek`), `position` (seconds, with `seek`) |
| `clip_exported` | Backtracking has written a clip (`clips`). | `files` (absolute paths), `sample_rate`, `frames` |
| `control_access` | Right after `welcome`, and whenever the user changes the switch (`control`). | `allowed` |
| `control_reply` | A `control` request is answered (`control`). | `id`, and `result` or `error` |
| `language` | The user changes the language of the windows. Send `describe` and `message` again in that language. On macOS the change waits for the next start, and `welcome` tells it. | `language` |
| `quit` | The add-on should exit. | none |

Backtracking remembers the format the user picked for each source. After an add-on's first
`describe` it sends `select_format` again when the remembered format is offered and differs from
the one in use, so an add-on does not have to store that choice itself.

### 4.4 Control

An add-on with the `control` capability can drive Backtracking the way a person at the window
does: read what it is doing, pause and start capture, select a stretch, save it as files, and
change the sources. This is how an assistant or a script works with Backtracking from outside it.

**Consent.** Declaring `control` is not enough. Each add-on that declares it gets its own switch
on the Add-ons page, "Let this add-on control Backtracking (start and pause recording, select,
save files, change sources)", which is off when the add-on is installed. A line under it says that
the add-on can then also clear the audio held, play audio, save to any folder and add sources such
as a microphone. While the switch is off every request is refused with `not_allowed`, and the
Add-ons page notes that the add-on asked. The
choice is kept per add-on id across restarts and updates, and forgotten when the add-on is
removed. The install screen lists the capability. The host tells the add-on where it stands with
`control_access`, right after `welcome` and again whenever the user changes the switch:

```json
{"type":"control_access","allowed":false}
```

Switching it off refuses every request that is still waiting with `not_allowed`. While an add-on
acts, the status line under the waveform says so, for example "Saved snapshot 3 WAV files in
D:\Clips · by Example control", and a selection the add-on made reads "Selection · by Example
control".

**Requests and replies.** The add-on sends `control` with an `id` it chooses (a string of 1 to
64 characters without control characters) and a `command`; the command's fields sit beside it.
The host answers every request exactly once with `control_reply` carrying the same `id` and either
`result` or `error`, never both. Replies can arrive in a different order from the requests.

```json
{"type":"control","id":"c1","command":"select","from_seconds_ago":2,"to_seconds_ago":0}
{"type":"control_reply","id":"c1","result":{"state":{…}}}
{"type":"control_reply","id":"c2","error":{"code":"busy","message":"Backtracking is busy with a save being written; try again shortly"}}
```

A request that cannot be read (no id, an unknown command, a field of the wrong type) is answered
with an error rather than closing the connection. Its reply has `"id":null` when the request had
no usable id. A line that is not JSON at all, or longer than 65 536 bytes, still closes the
connection as in section 4.

**Commands.** Times are seconds; frames count from the start of the capture at its sample rate;
lanes are named by their letters, `A` to `BL`; rows count from 1 at the top of a lane, as their
tooltips do.

| `command` | Fields | What it does |
| --- | --- | --- |
| `get_state` | none | Nothing; the reply carries the state. |
| `list_sources` | none | The reply adds `sources`: what can be added as a lane, each with `id`, `kind` and `name`. |
| `start_capture` | none | Starts or resumes capture, as the toolbar's start button does. |
| `pause_capture` | none | Pauses capture; the audio held stays. |
| `clear_history` | none | Throws the audio held away, as Clear does. |
| `select` | `from_seconds_ago` and optional `to_seconds_ago` (default 0), or `start_frame` and `end_frame` | Selects that stretch, as a drag across the waveform does. Seconds count back from the newest audio held when the request is answered, also while an earlier selection is open. A stretch longer than what is held is cut to it; the reply says what was selected. |
| `clear_selection` | none | Drops the selection, as Escape does. |
| `choose_rows` | `lane`, or `first` and `last` (each `{"lane":"A","row":1}`), or neither | Which rows the selection covers: every row of one lane, the rows from `first` to `last`, or with neither every row ("Edit separately" off). Turns "Edit separately" on when needed. |
| `set_view` | `seconds`, or `start_frame` and `end_frame`, or neither | Shows the newest `seconds`, those frames, or everything held. |
| `save` | optional `folder` (absolute; made when missing) | Writes the selection, or everything held when nothing is selected, as WAV files, exactly as Save does, into `folder` or the folder Save uses. On Windows `folder` has to be on a drive (`D:\Clips`) or in the folder Save uses. Any other network address (`\\server\share`) is refused with `invalid_request`, because it would send the audio to that server. |
| `play_preview` | none | Plays the selection, as Space does. |
| `stop_preview` | none | Stops it. |
| `add_source` | `source`, an `id` from `list_sources` | Adds it as the next lane. |
| `remove_source` | `lane` | Removes that lane; the lanes after it move up a letter. The only lane cannot be removed. |

`save` is an add-on's way to drag a clip out of the window: the files are the ones Save writes
for the same selection and rows. Its reply comes only once every file is completely written, and
lists them:

```json
{"type":"control_reply","id":"c4","result":{
  "folder":"D:\\Clips",
  "files":[
    {"path":"D:\\Clips\\Backtracking_Test tone_A_2026-11-24_16-50-28_2.0s.wav","kind":"wav","lane":"A","channels":2,"sample_rate":48000,"frames":96000},
    {"path":"D:\\Clips\\Backtracking_Test tone_B_2026-11-24_16-50-28_2.0s.wav","kind":"wav","lane":"B","channels":2,"sample_rate":48000,"frames":96000}
  ],
  "state":{…}}}
```

`kind` is `wav`, or `positions` for the positions file written beside a lane's object audio.
`lane`, `channels`, `sample_rate` and `frames` are left out when they are not known.

`add_source` and `remove_source` start a new, empty history, as changing the sources on the
Sources page does: the audio held until then is gone. Their reply says so with
`"history_restarted":true`. Save first what should be kept.

**State.** Every successful reply holds `state`, read after the command:

```json
{"capturing":false,"recording":false,"problem":null,"sample_rate":48000,
 "lanes":[
   {"lane":"A","source":{"id":"addon\tcom.example.test-tone\tmain","kind":"addon","name":"Test tone"},"channels":2,"route":"merged","problem":null},
   {"lane":"B","source":{"id":"addon\tcom.example.test-tone\tmain","kind":"addon","name":"Test tone"},"channels":1,"route":"left","problem":null}],
 "history":{"start_frame":0,"end_frame":327840,"seconds":6.83},
 "selection":{"start_frame":233760,"end_frame":329760,"seconds":2.0,"from_seconds_ago":2.0,"to_seconds_ago":0.0},
 "view":{"start_frame":0,"end_frame":327840,"seconds":6.83},
 "separate_rows":false,"chosen_rows":[],"preview_playing":false,
 "save_folder":"D:\\Clips","drag_folder":"C:\\Users\\me\\AppData\\Local\\Backtracking\\exports\\output",
 "busy":null}
```

`history` is the audio held now. `view` is what the window shows, which stands still while a
selection is open. (The macOS app and Windows versions up to 0.2.2 do not tell the two apart:
`history` and the seconds of `select` count from the audio the window showed last, which is old
while a selection is open or the window is hidden. There, keep the window on screen, and send
`clear_selection` and wait for its reply before `select`.)

`capturing` is true when capture is on, `recording` when audio is also arriving. `problem` says
what stops capture. `sample_rate` is 0 before any audio has arrived. A lane's `source.kind` is
`system`, `default-microphone`, `microphone`, `application`, `sender` or `addon`, and `route` is
`merged`, `left`, `right`, `center`, `mid`, `side` or `all`. `chosen_rows` lists the rows the
selection covers while `separate_rows` is on (`lane`, `row`, `label`); empty means every row.
`busy` says why commands that change something would be refused now, when they would.

**Errors.** `code` is stable and meant for programs; `message` is for people and may change.

| `code` | When |
| --- | --- |
| `not_declared` | The add-on's manifest does not declare `control`. |
| `not_allowed` | The user has not switched control on for this add-on, or switched it off while the request waited. |
| `invalid_request` | No usable `id`, no `command`, a field of the wrong type or out of range, both forms of a command's fields at once, or a `folder` that `save` does not take. |
| `request_too_large` | The line is longer than 16 384 bytes. |
| `unknown_command` | This Backtracking does not know the command. |
| `too_many_requests` | 8 requests from this add-on are already waiting for replies. |
| `duplicate_id` | A request with this `id` is still waiting for its reply. |
| `busy` | A drag in the window, a drag-out or a save is under way, or the capture could not say what it holds just then. `get_state`, `list_sources` and `stop_preview` are answered anyway. |
| `not_found` | No such lane, row or source, or frames outside the audio held. |
| `no_audio` | Nothing has been captured yet, or the stretch holds no audio. |
| `no_selection` | `play_preview` without a selection. |
| `failed` | The command was tried and did not work; `message` says why. |
| `timeout` | No answer within the time below. The command may still finish. |

**Limits.** A request is at most 16 384 bytes. At most 8 requests from one add-on wait for replies
at once. Every request is answered within 10 seconds, or 120 seconds for `save`, if necessary
with `timeout`; a reply that would come later is dropped.

**Not offered.** There is no command for the add-on's own switch or any other add-on's, for
installing, removing, enabling or disabling add-ons, for other Options, for opening files, for
quitting, or for updates. Those stay with the user.

Rust add-ons use `Client::control(&command)`, which picks ids, matches each reply to its request
and waits a little longer than the host's limit, or `Client::send_control` and
`Client::wait_control` to have several requests waiting. `Client::control_allowed` holds the last
`control_access`. `crates/backtracking-addon/examples/control_example.rs` is a complete add-on.
A Model Context Protocol server can be written as such an add-on, so that an AI assistant works
with Backtracking through these commands.

## 5. Audio: the Sender stream

A source's audio travels on Backtracking's Sender protocol, the one the Backtracking plug-in uses.
Rust add-ons use `backtracking_core::SenderEndpoint`. The wire format is small enough to implement
directly:

**Registration.** The Sender picks an id (up to 72 characters of hex digits and `-`), listens on a
TCP port on `127.0.0.1`, and writes the file `<senders>/<id>.sender` containing five
tab-separated fields: port, `1` if audio is available or `0`, sample rate, channel count, name.
It rewrites the file at least every 2 seconds; a file older than 8 seconds is treated as gone.
Write to a temporary name and rename. Delete the file on exit.

`<senders>` is `%LOCALAPPDATA%\Backtracking\senders-v1` on Windows,
`~/Library/Application Support/Backtracking/senders-v1` on macOS, and
`$XDG_RUNTIME_DIR/Backtracking/senders-v1` on Linux (`~/.local/state/Backtracking/senders-v1`
when that variable is not set).

**Connection.** Backtracking connects and sends the byte `A` followed directly by the id, with
nothing after it, to receive audio. Close a connection that sends anything else. (The byte `S`
followed by the id is a request Backtracking makes to its own plug-in; an add-on closes it too.)

**Packets.** After `A` the Sender writes packets, all little-endian:

| Bytes | Field |
| --- | --- |
| 4 | `BTA1` |
| 8 | Time of the packet's first frame in nanoseconds on the monotonic clock (`QueryPerformanceCounter` on Windows, `mach_absolute_time` on macOS, `CLOCK_MONOTONIC` on Linux). |
| 4 | Sample rate. Must equal the registered rate. |
| 4 | Frame count, 1 to 8192. |
| 4 | Bar marker count. |
| 4 × markers | Frame offsets of bar starts inside this packet, ascending. |
| 4 × frames × channels | 32-bit float samples, interleaved. |

**Channels.** A Sender carries 1 to 64 channels at 8 000 to 384 000 Hz. A packet holds at most
65 536 samples, so at most `65536 / channels` frames when that is below 8192. Changing the channel
count or sample rate re-registers the Sender; Backtracking reconnects and goes on in the history it
holds. A lane keeps its channels while each of the new ones has a place among them, by its label and
group. Otherwise it takes the new channels, and the audio it holds goes on in those of the same
label and group. Only a lane whose channels cannot be matched either way starts over, so keep the
labels of channels that stay the same. Backtracking 0.2.2 and earlier start a new capture instead,
which clears the audio held in every lane.
When a source disappears, every lane keeps its audio and the affected lane reports that the source
is gone. It records on when the source returns.
Changing only groups or channel labels updates the display without clearing audio.
Backtracking 0.2.0 and earlier list only 1- and 2-channel Senders.

**Timing.** Publish audio at the pace it should be heard, stamped with the time it is heard.
Backtracking aligns sources by these timestamps. Read the clock when a stretch of audio starts
(the first packet, and the first after a gap or a format change) and count frames from there:
each later packet's time is the previous packet's time plus its length. The example does it
this way. A clock read for every packet moves with how late the add-on's thread woke up, and
two things go wrong. When another source is captured beside the add-on, Backtracking takes a
packet whose time is more than about two frames away from where the previous packet ended as
the start of a new stretch, and fades the audio out and in for 2 ms around it: with a clock
read per packet that happens at every packet. And `positions` stamped with such times move
with them.

Audio paced by anything other than this clock, such as a sound card, drifts away from it: at 100
parts per million the count is a second off after about three hours. Read the clock again, which
starts a new stretch, once the two are 80 ms apart. The plug-in does the same.

Backtracking closes the connection when a packet is stamped more than 10 seconds ahead of the
clock. The source shows the error on Windows, and that it is waiting for sound on macOS. The usual
cause is a wall-clock time in its place, such as Python's `time.time_ns()`. Version 0.2.2 and
earlier take such a packet, and every source captured beside it stops recording.

## 6. Being a good guest

- Produce only what is asked for. Render the selected format, not all of them, and offer costly
  extras (for example separate objects) as a setting that is off by default.
- Keep `describe` truthful: the groups must match the stream at the moment it is sent. Re-register
  the Sender first, then send `describe`.
- Send `positions` only when something changed, apart from the once-per-second update while
  playing. Each message still contains the full known state.
- Give audio threads priority over everything else you do, and back off background work under load.
- Exit promptly on `quit` and when the connection closes.

## 7. Versions

`contract` is a whole number. Additions that old add-ons and old hosts can ignore (new message
types, new optional fields) do not change it. A new capability does not change it either: an
add-on that declares one in `capabilities` is refused by a Backtracking that does not know it, and
installs on one that does. In `optional_capabilities` it installs on both.
`control` was added this way: a Backtracking from before it, such as the released 0.2.1, shows
a package that declares it in `capabilities` as broken, with the message that a newer Backtracking is needed. New commands, state
fields and error codes may be added to `control` later; ignore fields you do not know and treat
an unknown `code` like `failed`. A change that would break an existing add-on raises the number, and the host keeps
accepting the previous number for at least one release.

### macOS host paths and execution

On macOS the normal data root is `~/Library/Application Support/Backtracking`.
The application passes this root (or an isolated test root) to the add-on host.
Installed folders live in `addons/<id>`, private add-on data in `addon-data/<id>`,
logs in `addon-logs`, and Sender registrations in `senders-v1`. Build a package with a matching
`macos-aarch64` or `macos-x86_64` run entry. Each named run program must exist
in the archive. The macOS installer gives the selected program owner execute
permission and preserves the package's quarantine attribute on extracted files.
An executable must satisfy the operating system's launch and signing requirements.
Launch errors are reported through the add-on state.
