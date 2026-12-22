# DCS-BIOS DDI adapter catalog

This catalog is bundled with the DCS-BIOS adapter so Manager does not need a DCS
installation on the Manager machine. It contains the F-16C 50 MFD Left/MFD
Right and F/A-18C Left DDI/Right DDI push-button controls used by the DDI
mapping UI, including their input interfaces and output definitions. Brightness
and contrast controls, AMPCD, and UFC controls are intentionally excluded: the
current DDI firmware emits only `ControlValue::Button` events.

The source is the DCS-BIOS v0.11.7 `F-16C_50.json` and
`FA-18C_hornet.json` control references. When the adapter catalog is updated,
regenerate the filtered JSON from the pinned DCS-BIOS release and review the
control list before committing it.

## Role button order

Role logical controls `button-0`..`button-19` follow the DDI physical
pushbutton layout: button 1 (index 0) is the lowest pushbutton on the left side,
and numbering continues clockwise around the bezel (F/A-18C `PB_01`..`PB_20`
order). For that reason the F-16C MFD categories are reordered to that physical
slot order (`MFD_L_16`..`MFD_L_20`, then `MFD_L_1`..`MFD_L_15`, and likewise for
`MFD_R_*`), while the F/A-18C DDI categories remain in `PB_01`..`PB_20` order.
The Manager Rust and frontend mapping builders both consume this ordered control
list, so logical Button 1 maps to the same physical button position in every
aircraft profile.
