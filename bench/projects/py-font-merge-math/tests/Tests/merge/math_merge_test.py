"""Merging fonts with a MATH table, from the project's own test of the change."""

import io

from fontTools import ttLib
from fontTools.fontBuilder import FontBuilder
from fontTools.merge import Merger
from fontTools.otlLib.builder import buildMathTable
from fontTools.ttLib.tables._g_l_y_f import Glyph


def _compile(font):
    buf = io.BytesIO()
    font.save(buf)
    buf.seek(0)
    return buf


def _merge_and_recompile(fontfiles):
    return ttLib.TTFont(_compile(Merger().merge(fontfiles)))


def _make_fontfile_with_MATH(glyphs, **kwargs):
    glyphOrder = [".notdef"] + glyphs
    fb = FontBuilder(unitsPerEm=1000)
    fb.setupGlyphOrder(glyphOrder)
    fb.setupCharacterMap({})
    fb.setupGlyf({gn: Glyph() for gn in glyphOrder})
    fb.setupHorizontalMetrics({gn: (500, 0) for gn in glyphOrder})
    fb.setupHorizontalHeader()
    fb.setupNameTable({"familyName": "TestMATH", "styleName": "Regular"})
    fb.setupOS2()
    fb.setupPost()
    if kwargs:
        buildMathTable(fb.font, **kwargs)
    return _compile(fb.font)


def _first():
    return _make_fontfile_with_MATH(
        ["a", "parenleft", "parenleft.size1"],
        constants={"AxisHeight": 250},
        italicsCorrections={"a": 10},
        mathKerns={"a": {"TopRight": ([100], [10, 20])}},
        minConnectorOverlap=20,
        vertGlyphVariants={
            "parenleft": [("parenleft", 700), ("parenleft.size1", 1000)]
        },
    )


def _second():
    return _make_fontfile_with_MATH(
        ["b", "integral", "minus"],
        constants={"AxisHeight": 300},
        italicsCorrections={"b": 20},
        topAccentAttachments={"b": 250},
        extendedShapes={"integral"},
        minConnectorOverlap=30,
        horizGlyphVariants={"minus": [("minus", 500)]},
    )


def _check(merged):
    table = merged["MATH"].table
    assert table.MathConstants.AxisHeight.Value == 250

    glyphInfo = table.MathGlyphInfo
    italics = glyphInfo.MathItalicsCorrectionInfo
    assert italics.Coverage.glyphs == ["a", "b"]
    assert [v.Value for v in italics.ItalicsCorrection] == [10, 20]
    topAccent = glyphInfo.MathTopAccentAttachment
    assert topAccent.TopAccentCoverage.glyphs == ["b"]
    assert [v.Value for v in topAccent.TopAccentAttachment] == [250]
    assert glyphInfo.ExtendedShapeCoverage.glyphs == ["integral"]
    assert glyphInfo.MathKernInfo.MathKernCoverage.glyphs == ["a"]
    assert len(glyphInfo.MathKernInfo.MathKernInfoRecords) == 1

    variants = table.MathVariants
    assert variants.MinConnectorOverlap == 20
    assert variants.VertGlyphCoverage.glyphs == ["parenleft"]
    assert [
        r.VariantGlyph for r in variants.VertGlyphConstruction[0].MathGlyphVariantRecord
    ] == ["parenleft", "parenleft.size1"]
    assert variants.HorizGlyphCoverage.glyphs == ["minus"]
    assert [
        r.VariantGlyph
        for r in variants.HorizGlyphConstruction[0].MathGlyphVariantRecord
    ] == ["minus"]


def test_merge_MATH():
    _check(_merge_and_recompile([_first(), _second(), _make_fontfile_with_MATH(["c"])]))


def test_merge_MATH_after_a_font_without_one():
    _check(_merge_and_recompile([_make_fontfile_with_MATH(["c"]), _first(), _second()]))
