#!/usr/bin/env python3
"""R1 adapter (D-222): FT-710 TUNER/LINEAR to the shack interface R1 port.

Writes r1-adapter.kicad_sch, r1-adapter.kicad_sym, r1-adapter.kicad_pro (merged), sym-lib-table and fp-lib-table.
Run from this folder: python3 gen_r1_adapter_sch.py. Same input gives the same files (uuid5).

The R1 port follows wrong FT-710 pin numbers (M-143). The adapter maps each FT-710 pin to the R1 pin with the same
function. J1 (RADIO) pins 1 to 8 run top to bottom; J2 (R1) pins are drawn in the order of the J1 function, so each
connection is one straight wire.
"""
import json, os, uuid

NS = uuid.uuid5(uuid.NAMESPACE_URL, "pe1rgu/hf-antenna-switch/r1-adapter")
U = lambda *k: str(uuid.uuid5(NS, "/".join(map(str, k))))
ROOT = U("root")
PROJ = "r1-adapter"
REV, DATE = "A", "2026-11-29"
FP = "shack-interface:MiniDIN-8_SameSky_MD-80SM_Horizontal"

# function rows: (net, FT-710 pin, FT-710 name, R1 pin, R1 name as drawn on the shack interface)
ROWS = [("+13V_OUT", 1, "+13V OUT", 6, "+13V"),
        ("TX_GND", 2, "TX GND", 8, "TX GND"),
        ("GND", 3, "GND", 5, "GND"),
        ("BAND_A", 4, "BAND A", 7, "BAND A"),
        ("BAND_B", 5, "BAND B", 4, "BAND B"),
        ("BAND_C", 6, "BAND C", 3, "BAND C"),
        ("BAND_D", 7, "BAND D", 1, "BAND D"),
        ("TX_INH", 8, "TX INH", 2, "TX INH")]
assert sorted(r[1] for r in ROWS) == list(range(1, 9)) and sorted(r[3] for r in ROWS) == list(range(1, 9))

PY = [8.89 - 2.54 * k for k in range(8)]           # pin rows in symbol units (y up)
BODY = (7.62, 11.43)                                # half width, half height


def font(s=1.27, extra=""):
    return f"(effects (font (size {s} {s})){extra})"


def sym_def(name, desc, pins, side):
    """pins: list of (number, name, y); side +1 = pins on the right (end at x +10.16), -1 = on the left."""
    x_end = 10.16 * side
    ang = 180 if side > 0 else 0
    out = [f'(symbol "{name}" (pin_names (offset 1.016)) (exclude_from_sim no) (in_bom yes) (on_board yes)',
           f'  (property "Reference" "J" (at 0 {BODY[1] + 1.27} 0) {font()})',
           f'  (property "Value" "{name}" (at 0 {-BODY[1] - 5.08} 0) {font()})',
           f'  (property "Footprint" "{FP}" (at 0 0 0) (hide yes) {font()})',
           f'  (property "Datasheet" "" (at 0 0 0) (hide yes) {font()})',
           f'  (property "Description" "{desc}" (at 0 0 0) (hide yes) {font()})',
           f'  (symbol "{name}_0_1" (rectangle (start {-BODY[0]} {BODY[1]}) (end {BODY[0]} {-BODY[1]})'
           f' (stroke (width 0.254) (type default)) (fill (type background))))',
           f'  (symbol "{name}_1_1"']
    for num, pname, y in pins:
        out.append(f'    (pin passive line (at {x_end} {y:.2f} {ang}) (length 2.54)'
                   f' (name "{pname}" {font()}) (number "{num}" {font()}))')
    out.append(f'    (pin passive line (at 0 {-BODY[1] - 2.54} 90) (length 2.54)'
               f' (name "SHIELD" {font()}) (number "9" {font()}))')
    out.append("  )")
    out.append(")")
    return "\n".join(out)


J1_PINS = [(r[1], r[2], PY[k]) for k, r in enumerate(ROWS)]
J2_PINS = [(r[3], r[4], PY[k]) for k, r in enumerate(ROWS)]
SYMS = {
    "FT710_TUNER_LINEAR": sym_def("FT710_TUNER_LINEAR", "Mini-DIN 8 socket to the FT-710 TUNER/LINEAR jack (straight cable). "
                                  "Pin-out: Yaesu FT-710 CAT manual 2306-C (M-143). Pin 9 = shield", J1_PINS, +1),
    "SHACK_R1": sym_def("SHACK_R1", "Mini-DIN 8 socket to the shack interface R1 port (straight cable). Pin names as the R1 port "
                        "is drawn (D-71). Pin 9 = shield", J2_PINS, -1),
}

# placement on A4 (mm, y down)
J1_AT, J2_AT = (101.6, 88.9), (185.42, 88.9)


def pin_xy(at, side, y):
    return (round(at[0] + 10.16 * side, 2), round(at[1] - y, 2))


def place(ref, sym, at, pins, value):
    pin_uuids = "\n".join(f'    (pin "{p}" (uuid "{U(ref, "pin", p)}"))' for p in [q[0] for q in pins] + [9])
    return f"""  (symbol (lib_id "{PROJ}:{sym}") (at {at[0]} {at[1]} 0) (unit 1) (body_style 1) (exclude_from_sim no) (in_bom yes)
    (on_board yes) (in_pos_files yes) (dnp no) (uuid "{U(ref)}")
    (property "Reference" "{ref}" (at {at[0]} {at[1] - BODY[1] - 1.27} 0) {font()})
    (property "Value" "{value}" (at {at[0]} {at[1] + BODY[1] + 5.08} 0) {font()})
    (property "Footprint" "{FP}" (at {at[0]} {at[1]} 0) (hide yes) {font()})
    (property "Datasheet" "" (at {at[0]} {at[1]} 0) (hide yes) {font()})
    (property "Description" "Same Sky MD-80SM (second source Kycon KMDGX-8S-BS, D-85)" (at {at[0]} {at[1]} 0) (hide yes) {font()})
{pin_uuids}
    (instances (project "{PROJ}" (path "/{ROOT}" (reference "{ref}") (unit 1))))
  )"""


items = []
wires = []                                          # (x1, y1, x2, y2)
labels = []                                         # (name, x, y)
for k, r in enumerate(ROWS):
    a = pin_xy(J1_AT, +1, PY[k])
    b = pin_xy(J2_AT, -1, PY[k])
    wires.append((a[0], a[1], b[0], b[1]))
    labels.append((r[0], a[0] + 12.7, a[1]))
# shield: J1 pin 9 down, across, up to J2 pin 9
s1 = (J1_AT[0], round(J1_AT[1] + BODY[1] + 2.54, 2))
s2 = (J2_AT[0], round(J2_AT[1] + BODY[1] + 2.54, 2))
ys = round(s1[1] + 7.62, 2)
wires += [(s1[0], s1[1], s1[0], ys), (s1[0], ys, s2[0], ys), (s2[0], ys, s2[0], s2[1])]
labels.append(("SHIELD", s1[0] + 12.7, ys))

# no wire may end on the middle of another wire (kicad.md); here all wires end on pins or on each other's ends
ends = {(w[0], w[1]) for w in wires} | {(w[2], w[3]) for w in wires}
for w in wires:
    for e in ends:
        on = (w[0] == w[2] == e[0] and min(w[1], w[3]) < e[1] < max(w[1], w[3])) or \
             (w[1] == w[3] == e[1] and min(w[0], w[2]) < e[0] < max(w[0], w[2]))
        assert not on, (w, e)

for i, w in enumerate(wires):
    items.append(f'  (wire (pts (xy {w[0]} {w[1]}) (xy {w[2]} {w[3]})) (stroke (width 0) (type default)) (uuid "{U("wire", i)}"))')
for name, x, y in labels:
    items.append(f'  (label "{name}" (at {x} {y} 0) (fields_autoplaced yes) {font(1.27, " (justify left bottom)")} (uuid "{U("label", name)}"))')

# function frame and texts
fx0, fy0, fx1, fy1 = 76.2, 63.5, 210.82, 121.92
items.append(f'  (rectangle (start {fx0} {fy0}) (end {fx1} {fy1}) (stroke (width 0.254) (type dash)) (fill (type none)) (uuid "{U("frame")}"))')
items.append(f'  (text "R1 ADAPTER: FT-710 TUNER/LINEAR TO SHACK R1" (exclude_from_sim no) (at {fx0 + 1.27} {fy0 + 1.27} 0)'
             f' (effects (font (size 1.524 1.524) (bold yes)) (justify left top)) (uuid "{U("title")}"))')
note = ("J1 RADIO: straight Mini-DIN 8 cable to the FT-710 TUNER/LINEAR jack (menu TUN/LIN PORT SELECT = LINEAR).\\n"
        "J2 R1: straight Mini-DIN 8 cable to the shack interface R1 port.\\n"
        "Each wire joins the FT-710 pin to the R1 pin with the same function (M-143, D-222).\\n"
        "Shield (pin 9) runs through; it is not joined to GND (the R1 port bonds its shield to CHASSIS).\\n"
        "The R1 port pin mapping changes in the next shack interface revision; this adapter is then not needed.")
items.append(f'  (text "{note}" (exclude_from_sim no) (at {fx0 + 1.27} {fy1 + 3.81} 0) {font(1.27, " (justify left top)")} (uuid "{U("note")}"))')

lib_syms = "\n".join("  " + SYMS[n].replace("\n", "\n  ").replace('(symbol "' + n + '"', '(symbol "' + PROJ + ":" + n + '"', 1)
                     for n in SYMS)
sch = f"""(kicad_sch (version 20260306) (generator "gen_r1_adapter_sch.py") (generator_version "10.0")
  (uuid "{ROOT}")
  (paper "A4")
  (title_block (title "R1 adapter: FT-710 TUNER/LINEAR to shack interface R1") (date "{DATE}") (rev "{REV}")
    (company "PE1RGU - Shack Relay Matrix") (comment 1 "M-143, D-222") (comment 2 "Generated by gen_r1_adapter_sch.py"))
  (lib_symbols
{lib_syms}
  )
{place("J1", "FT710_TUNER_LINEAR", J1_AT, J1_PINS, "RADIO (FT-710)")}
{place("J2", "SHACK_R1", J2_AT, J2_PINS, "R1 (shack)")}
{chr(10).join(items)}
  (sheet_instances (path "/" (page "1")))
  (embedded_fonts no)
)
"""
with open(f"{PROJ}.kicad_sch", "w") as f:
    f.write(sch)

with open(f"{PROJ}.kicad_sym", "w") as f:
    f.write('(kicad_symbol_lib (version 20251024) (generator "gen_r1_adapter_sch.py") (generator_version "10.0")\n')
    for n in SYMS:
        f.write("  " + SYMS[n].replace("\n", "\n  ") + "\n")
    f.write(")\n")

with open("sym-lib-table", "w") as f:
    f.write('(sym_lib_table\n  (version 7)\n  (lib (name "r1-adapter")(type "KiCad")(uri "${KIPRJMOD}/r1-adapter.kicad_sym")(options "")(descr "R1 adapter symbols"))\n)\n')
with open("fp-lib-table", "w") as f:
    f.write('(fp_lib_table\n  (version 7)\n  (lib (name "shack-interface")(type "KiCad")(uri "${KIPRJMOD}/../shack-interface/lib/shack-interface.pretty")'
            '(options "")(descr "Shack interface footprints (MD-80SM, D-100)"))\n)\n')

# project file: merge, keep KiCad's own settings (kicad.md)
pro_path = f"{PROJ}.kicad_pro"
pro = json.load(open(pro_path)) if os.path.exists(pro_path) else {"meta": {"filename": pro_path, "version": 3}}
pro.setdefault("schematic", {})["top_level_sheets"] = [{"filename": f"{PROJ}.kicad_sch", "name": PROJ, "uuid": ROOT}]
ns = pro.setdefault("net_settings", {})
ns["classes"] = [{"name": "Default", "clearance": 0.2, "track_width": 0.254, "via_diameter": 0.6, "via_drill": 0.3,
                  "wire_width": 6, "bus_width": 12, "line_style": 0, "schematic_color": "rgba(0, 0, 0, 0.000)",
                  "pcb_color": "rgba(0, 0, 0, 0.000)", "priority": 2147483647}]
ns.setdefault("meta", {"version": 4})
with open(pro_path, "w") as f:
    json.dump(pro, f, indent=2)
print("written:", PROJ + ".kicad_sch", PROJ + ".kicad_sym", pro_path)
