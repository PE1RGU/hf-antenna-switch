# R1 adapter: order sheet (JLCPCB)

Board: R1 adapter rev A (D-222, M-143, M-144). FT-710 TUNER/LINEAR (straight cable) to the shack interface R1 port (straight cable).
Files: `r1-adapter_revA_gerbers.zip` (kicad-cli 10.0.5, 2026-12-07: Gerber X2 with Protel extensions, solder mask subtracted from the silkscreen; Excellon in mm, PTH and NPTH separate, slots as G85, drill maps). Parts list: `bom_hand_assembly.csv`.

Checks at the export (2026-12-07): ERC 0; DRC with zone refill 0 violations, 0 unconnected, 0 schematic parity issues. PTH drill: 0.3 mm x 16 (vias), 1.0 mm x 16 (socket pins), 0.8 mm slots x 6 (shield tabs); NPTH: none (empty file). Copper and silkscreen layers rendered from the zip and checked by eye.

## JLCPCB settings

| Setting | Value |
|---|---|
| Base material | FR-4 |
| Layers | 2 |
| Dimensions | 40.0 x 22.0 mm |
| Quantity | 5 (minimum) |
| Thickness | 1.6 mm |
| Copper | 1 oz |
| Min track / clearance | 0.254 / 0.2 mm |
| Via | 0.6 / 0.3 mm (16), tented |
| Surface finish | ENIG (HASL lead-free also fits: through-hole only) |
| Solder mask / silkscreen | Green / white |
| Mark on PCB | Remove mark |

No assembly: two through-hole parts.

## Parts (by hand)

| Ref | Part | First source | Second source |
|---|---|---|---|
| J1, J2 | Mini-DIN 8 socket, right angle, shielded | Same Sky MD-80SM (DigiKey CP-2280-ND) | Kycon KMDGX-8S-BS (fits the land, M-133) |

Cables: two straight Mini-DIN 8 male to male cables, all 8 cores 1:1: DAP Audio MiniDin 8 - MiniDin 8 150 cm (Bol 9200000021019309).

## Before use

- Check every path with the meter: radio side pin to R1 side pin 1-6, 2-8, 3-5, 4-7, 5-4, 6-3, 7-1, 8-2; shield to shield; no other connection.
- J1 (RADIO, FT-710) is the socket on the left of the front silkscreen, J2 (R1, SHACK) on the right. Do not swap the cables.
- First power-up with the radio: TP201 on the shack interface must not show 13 V.
