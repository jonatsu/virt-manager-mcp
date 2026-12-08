# Screen and input

This page covers `screenshot`, `send_keys`, `type_text`, `mouse` and the screen conditions of `wait_for`. They all use
the VM's graphical display, so an agent can drive guests that have no guest agent, such as installers and firmware
screens.

A display head is one screen of a VM's graphics device. Head 0 is the first and the default. `screenshot` and the screen
conditions take a `screen` number to pick another head, and `mouse` supports head 0 only.

## Take a screenshot and click

Take a screenshot of the whole screen:

```json
{
  "vm": "debian-test"
}
```

The reply gives the screenshot's size as `WxH`, for example `1280x720`. To click the middle of that screenshot, call
`mouse` with a point in it and pass the size back:

```json
{
  "vm": "debian-test",
  "action": "click",
  "x": 640,
  "y": 360,
  "image_width": 1280,
  "image_height": 720
}
```

The next section explains the coordinates.

## Coordinates

Coordinates are pixels of a full-screen screenshot: one from `screenshot` without a region, or one that a wait attached.
Each call that takes coordinates also takes that screenshot's size as `image_width` and `image_height`, and refuses a
point or region outside it. The server maps the point onto the screen proportionally, so a change of resolution keeps it
at the same relative place.

A `region` (`x`, `y`, `width`, `height`) on `screenshot` returns only that part of the screen. The server crops it at
full resolution before it downscales. The reply gives the region's place in the full-screen screenshot. A region
screenshot's pixels are not click coordinates.

## Screen conditions

`wait_for` has two screen conditions, `screen_settled` and `screen_text`. They read frames, which are screenshots of the
screen that the server captures every 500 ms. All screen conditions of one wait use the same display head.

`screen_settled` holds once no two consecutive frames differ in more than `max_changed_pixels` pixels for `settle_secs`.
`max_changed_pixels` defaults to 600, which lets a blinking cursor through. `settle_secs` defaults to 3 and ranges from
0.5 to the timeout less 0.5. This condition needs no OCR models.

`screen_text` matches a `pattern` against the text that OCR (optical character recognition) reads from the screen, or
from a `region`. A time-out
returns the last text read as `last_text`, so the agent can loosen its pattern. Each `screen_text` condition runs its
own OCR, so one pattern with alternatives (`a|b`) costs less than several conditions.

With `screenshot: true`, a match of any condition attaches a PNG that the server downscales to 1280 pixels wide. It
shows the frame that a screen condition matched, or a new capture of display head 0.

## Text recognition

`screen_text` needs the `ocrs` OCR models, about 12 MiB. [Install the text recognition models](../how-to/ocr-models.md)
covers how the server downloads or installs them, where they run, and how to update and remove them. Without the
models, `screen_text` is refused and `screen_settled` still works.

OCR misreads some text, such as a console `login:` read as `log in:`. A region or a tolerant pattern such as `log ?in:`
helps.

## Keyboard

`send_keys` presses key combinations, one after another. Write a combination as key names joined with `+`, such as
`ctrl+alt+delete`, `win+r` or `enter`. The key names are:

- the letters `a` to `z`, the digits `0` to `9` and `f1` to `f12`;
- `enter`, `esc`, `tab`, `space`, `backspace`, `delete`, `insert`, `home`, `end`, `pageup` and `pagedown`;
- `up`, `down`, `left` and `right`;
- `ctrl`, `alt`, `shift`, `win` (also `meta` and `super`), `altgr`, `menu`, `capslock` and `printscreen`;
- a single punctuation character.

`hold_ms` sets how long each combination is held, 50 ms by default.

`type_text` types printable ASCII on a US keyboard layout into whatever has focus, in a graphical session or on a text
console. `"\n"` presses Enter and `"\t"` presses Tab. The server checks the whole text first and refuses it, typing
nothing, when it holds a character that a US layout cannot type. Use `exec`, `write_file` or `console_write` for such
text. `delay_ms` sets the pause between keystrokes, 20 ms by default.

Some guests drop input sent too early. The Debian installer ignores keys sent within about 2 seconds of a new screen.
Wait for the screen's text, then for `screen_settled`, before you type.

## Mouse

`mouse` moves the pointer, clicks, double-clicks, drags or scrolls. It needs a USB tablet
(`<input type='tablet' bus='usb'/>`). VMs from `create_vm` and `create_vm_from_template` have one.

The server sends QEMU only `input-send-event` commands that it builds itself, through the QEMU monitor. libvirt then
marks the domain as tainted (`custom-monitor`). A taint is libvirt's note that a VM ran outside its normal support, not
an error. `virsh dominfo` shows it on a `Tainting:` line.

## Read-only mode

In read-only mode the server hides `screenshot`, `send_keys`, `type_text` and `mouse`. `wait_for` refuses the screen
conditions and the screenshot attachment.
