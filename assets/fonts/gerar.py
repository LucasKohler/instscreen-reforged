"""Gera as fontes derivadas da interface. Uso (precisa de fonttools e brotli):

    python assets/fonts/gerar.py anybody <Anybody-ExtraBold itálica.ttf>
    python assets/fonts/gerar.py mono <jetbrains-mono-latin-600-normal.woff2> <...-latin-ext-600...>
    python assets/fonts/gerar.py icones <material-symbols-outlined.woff2>

- Anybody-ExtraBold.ttf: a face embutida era a itálica (-10 graus); o design usa a reta.
- JetBrainsMono-SemiBold.ttf: peso 600 com o `letter-spacing: 0.08em` do design no avanço.
- MaterialSymbols.ttf: só os ícones usados, nos mesmos códigos Segoe que o código já usa.
"""

import math
import sys
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.merge import Merger
from fontTools.pens.recordingPen import DecomposingRecordingPen
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

AQUI = Path(__file__).parent

# Código -> (nome no Material Symbols, preenchido)
ICONES = {
    0xE001: ("radar", 0), 0xE002: ("link_off", 0), 0xE003: ("logout", 0), 0xE004: ("tune", 0),
    0xE005: ("speed", 0), 0xE006: ("help", 0), 0xE007: ("verified_user", 0),
    0xE008: ("terminal", 0), 0xE009: ("sensors", 0), 0xE00A: ("signal_cellular_alt", 1),
    0xE00B: ("badge", 0), 0xE00C: ("high_quality", 0), 0xE00D: ("swap_horiz", 0),
    0xE00E: ("videocam_off", 0), 0xE00F: ("lock_open", 0), 0xE010: ("arrow_forward", 0),
    0xE011: ("progress_activity", 0),
    0xE70D: ("expand_more", 0), 0xE70F: ("edit", 0), 0xE710: ("add", 0), 0xE711: ("close", 0),
    0xE712: ("more_horiz", 0), 0xE713: ("settings", 0), 0xE716: ("group", 0),
    0xE71A: ("stop", 1), 0xE71B: ("link", 0), 0xE720: ("mic", 0), 0xE723: ("attach_file", 0),
    0xE72B: ("arrow_back", 0), 0xE72C: ("refresh", 0), 0xE72E: ("lock", 0),
    0xE737: ("web_asset", 0), 0xE73E: ("check", 0), 0xE73F: ("fullscreen_exit", 0),
    0xE740: ("fullscreen", 0), 0xE74D: ("delete", 0), 0xE74F: ("volume_off", 1),
    0xE767: ("volume_up", 1), 0xE768: ("play_arrow", 1), 0xE769: ("pause", 1),
    0xE76E: ("mood", 0), 0xE774: ("public", 0), 0xE778: ("call_end", 1), 0xE77B: ("person", 0),
    0xE786: ("movie", 0), 0xE7BA: ("warning", 0), 0xE7E8: ("power_settings_new", 0),
    0xE7F4: ("desktop_windows", 0), 0xE7F6: ("volume_up", 1), 0xE7FC: ("sports_esports", 0),
    0xE80A: ("grid_view", 0), 0xE890: ("visibility", 0), 0xE896: ("download", 0),
    0xE898: ("arrow_upward", 0), 0xE8A5: ("description", 0), 0xE8A7: ("open_in_new", 0),
    0xE8B8: ("videocam", 1), 0xE8BD: ("chat", 0), 0xE8C8: ("content_copy", 0),
    0xE8D6: ("graphic_eq", 0), 0xE93E: ("podcasts", 1), 0xE945: ("bolt", 1),
    0xE9D9: ("bar_chart", 0), 0xEB9F: ("image", 0), 0xED1A: ("visibility_off", 0),
}


def anybody(origem):
    f = TTFont(origem)
    angulo = f["post"].italicAngle
    assert angulo < 0, "a origem precisa ser a itálica"
    k = math.tan(math.radians(angulo))
    glyf = f["glyf"]
    novos = {}
    for nome in f.getGlyphOrder():
        # Contornos simples no lugar dos compostos: o corte vale igual para os acentos.
        pen = TTGlyphPen(None)
        gravado = DecomposingRecordingPen(f.getGlyphSet())
        f.getGlyphSet()[nome].draw(gravado)
        gravado.replay(TransformPen(pen, (1, 0, k, 1, 0, 0)))
        novos[nome] = pen.glyph(dropImpliedOnCurves=False)
    for nome, g in novos.items():
        glyf[nome] = g
        g.recalcBounds(glyf)
        f["hmtx"][nome] = (f["hmtx"][nome][0], getattr(g, "xMin", 0) or 0)
    f["post"].italicAngle = 0
    f["hhea"].caretSlopeRun = 0
    f["OS/2"].fsSelection = (f["OS/2"].fsSelection & ~1) | 0x40
    f["head"].macStyle &= ~2
    limpar(f, ["GPOS", "GDEF", "fpgm", "prep", "cvt ", "gasp"], manter_kern=True)
    f.save(AQUI / "Anybody-ExtraBold.ttf")


def limpar(f, tabelas, manter_kern=False):
    for t in tabelas:
        if manter_kern and t in ("GPOS", "GDEF"):
            continue
        if t in f:
            del f[t]


def mono(*origens):
    partes = []
    for i, o in enumerate(origens):
        f = TTFont(o)
        f.flavor = None
        limpar(f, ["GSUB", "GPOS", "GDEF", "fpgm", "prep", "cvt ", "gasp"])
        tmp = AQUI / f"_mono{i}.ttf"
        f.save(tmp)
        partes.append(tmp)
    f = Merger().merge([str(p) for p in partes])
    extra = round(f["head"].unitsPerEm * 0.08)
    for nome, (avanco, lsb) in f["hmtx"].metrics.items():
        if avanco:
            f["hmtx"][nome] = (avanco + extra, lsb)
    f.save(AQUI / "JetBrainsMono-SemiBold.ttf")
    for p in partes:
        p.unlink()


def icones(origem):
    faces = []
    for fill in (0, 1):
        f = TTFont(origem)
        eixos = {a.axisTag: a.defaultValue for a in f["fvar"].axes}
        eixos.update(FILL=fill, wght=400)
        faces.append(instantiateVariableFont(f, eixos))
    upem = faces[0]["head"].unitsPerEm
    glifos = {".notdef": TTGlyphPen(None).glyph()}
    avancos = {".notdef": (upem, 0)}
    for codigo, (nome, fill) in ICONES.items():
        face = faces[fill]
        pen = TTGlyphPen(None)
        gravado = DecomposingRecordingPen(face.getGlyphSet())
        face.getGlyphSet()[glifo_da_ligadura(face, nome)].draw(gravado)
        gravado.replay(pen)
        g = pen.glyph()
        g.recalcBounds(None)
        glifos[f"u{codigo:X}"] = g
        avancos[f"u{codigo:X}"] = (upem, g.xMin)
    fb = FontBuilder(upem, isTTF=True)
    fb.setupGlyphOrder(list(glifos))
    fb.setupCharacterMap({c: f"u{c:X}" for c in ICONES})
    fb.setupGlyf(glifos)
    fb.setupHorizontalMetrics(avancos)
    fb.setupHorizontalHeader(ascent=upem, descent=0)
    fb.setupNameTable({"familyName": "Material Symbols instScreen", "styleName": "Regular"})
    fb.setupOS2(sTypoAscender=upem, sTypoDescender=0, usWinAscent=upem, usWinDescent=0)
    fb.setupPost()
    fb.save(AQUI / "MaterialSymbols.ttf")


def glifo_da_ligadura(face, nome):
    cmap = face.getBestCmap()
    letras = [cmap[ord(c)] for c in nome]
    for lookup in face["GSUB"].table.LookupList.Lookup:
        for sub in lookup.SubTable:
            sub = getattr(sub, "ExtSubTable", sub)
            for lig in getattr(sub, "ligatures", {}).get(letras[0], []):
                if lig.Component == letras[1:]:
                    return lig.LigGlyph
    raise SystemExit(f"ícone não encontrado: {nome}")


if __name__ == "__main__":
    {"anybody": anybody, "mono": mono, "icones": icones}[sys.argv[1]](*sys.argv[2:])
