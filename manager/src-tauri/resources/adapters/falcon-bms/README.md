# Falcon BMS F-16C MFD adapter profile

This catalog is bundled with the Falcon BMS adapter so Manager can map the
Upper Panel DDI roles to Falcon BMS cockpit callbacks without a BMS
installation on the Manager machine.

## Inputs

The profile exposes the 40 F-16C MFD Option Selection Buttons (OSB) as
`SimCBEOSB_1L`..`SimCBEOSB_20L` (left MFD) and `SimCBEOSB_1R`..`SimCBEOSB_20R`
(right MFD). BMS numbers OSBs clockwise starting at the top-left button.
Invoking a callback sends its name as a single UDP datagram to the
`falcon-bms-callbacker` endpoint (default `127.0.0.1:9027`). The callbacker
requires the callback to have a key assignment in the active BMS key file and
BMS to be running on the same Windows machine.

Role logical `button-0`..`button-19` follow the DDI physical pushbutton layout
(button 1 is the lowest button on the left side, clockwise around the bezel,
matching F/A-18C DDI `PB_01`..`PB_20`). BMS numbers the MFD OSBs clockwise from
the top-left OSB 1, which is DDI slot 6 in that layout. The built-in profile
therefore orders each category as `SimCBEOSB_16L`..`SimCBEOSB_20L`,
`SimCBEOSB_1L`..`SimCBEOSB_15L` (and likewise for `*R`) so logical Button 1
maps to the same physical button position in every aircraft profile.

## Outputs

Falcon BMS publishes MFD OSB labels in the Windows shared memory area
`FalconSharedOsbMemoryArea`. The profile exposes each OSB's two 8-byte label
lines as string outputs using a virtual address space:

- `0x1000` + index (`0..39`) * 17: `OsbLabel { line1[8], line2[8], inverted }`
- left MFD: indices `0..19` (`SimCBEOSB_1L`..`SimCBEOSB_20L`)
- right MFD: indices `20..39` (`SimCBEOSB_1R`..`SimCBEOSB_20R`)

Manager dispatches changed label output mappings to bound role output devices
as UTF-8 byte payloads. Full MFD display textures are not part of shared memory
and are not handled by this profile.

The profile was written for Falcon BMS 4.38 (F-16C Block 50/52) and its
`FlightData.h` shared memory definitions. See `docs/falcon-bms.md` for setup
and verification.
