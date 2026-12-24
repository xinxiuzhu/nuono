"""Build the embedded status fonts from Google Fonts' NotoSansSC[wght].ttf.

Requires fonttools.
Usage:
    python subset_status_font.py SOURCE.ttf OUTPUT.ttf [WEIGHT]
    WEIGHT defaults to 450 (Regular); pass 700 to build NuonoStatusSansBold.ttf.
"""

import sys
from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

weight = int(sys.argv[3]) if len(sys.argv) > 3 else 450
is_bold = weight >= 650

font = instantiateVariableFont(TTFont(sys.argv[1]), {"wght": weight}, inplace=True)
options = subset.Options()
options.name_IDs = [0, 1, 2, 3, 4, 5, 6, 13, 14]
subsetter = subset.Subsetter(options=options)
chinese = set()
for lead in range(0xA1, 0xF8):
    for trail in range(0xA1, 0xFF):
        try:
            chinese.update(map(ord, bytes((lead, trail)).decode("gb2312")))
        except UnicodeDecodeError:
            pass
subsetter.populate(
    unicodes=sorted(chinese) + list(range(0x20, 0x7F))
    + list(range(0xA0, 0x100))
    + list(range(0x2000, 0x2070))
    + list(range(0x3000, 0x3100))
    + list(range(0xFF00, 0xFFF0))
)
subsetter.subset(font)

if "OS/2" in font:
    font["OS/2"].usWeightClass = weight
    if is_bold:
        font["OS/2"].fsSelection = (font["OS/2"].fsSelection & ~0x0040) | 0x0020
if "head" in font and is_bold:
    font["head"].macStyle |= 0x0001

subfamily = "Bold" if is_bold else "Regular"
full_name = "Nuono Status Sans Bold" if is_bold else "Nuono Status Sans"
ps_name = "NuonoStatusSans-Bold" if is_bold else "NuonoStatusSans"
for record in font["name"].names:
    if record.nameID == 1:
        record.string = "Nuono Status Sans".encode(record.getEncoding())
    elif record.nameID == 2:
        record.string = subfamily.encode(record.getEncoding())
    elif record.nameID in (3, 4):
        record.string = full_name.encode(record.getEncoding())
    elif record.nameID == 6:
        record.string = ps_name.encode(record.getEncoding())

font.save(sys.argv[2])
