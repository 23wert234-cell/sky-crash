"""Slides with a designed look. Everything stays editable in PowerPoint and LibreOffice."""
import math
from pptx import Presentation
from pptx.chart.data import CategoryChartData
from pptx.dml.color import RGBColor
from pptx.enum.chart import XL_CHART_TYPE as CT, XL_LEGEND_POSITION as LP, XL_LABEL_POSITION as DL
from pptx.enum.shapes import MSO_SHAPE as SH
from pptx.enum.text import MSO_ANCHOR as AN, PP_ALIGN as AL
from pptx.util import Emu, Inches, Pt

# background, text, quiet text, card, accents
THEMES = {
    "ocean": ("FFFFFF", "10243A", "5B6B7C", "EEF4F9", ["0B6FB8", "14A3A8", "F2A541", "D9534F", "6C63B5"]),
    "forest": ("FBFCF8", "1D2B20", "5F6E62", "EDF3E8", ["2F7D4F", "8DB255", "D98E32", "4C8C99", "A65A49"]),
    "sunset": ("FFFBF7", "33202A", "7B6670", "FBEEE6", ["D1495B", "EDAE49", "30638E", "00798C", "8D5A97"]),
    "violet": ("FCFBFF", "221B3A", "6A6480", "F0EDFA", ["5B3FD1", "C04CB4", "2E9BD6", "F0A03C", "3BA776"]),
    "mono": ("FFFFFF", "161616", "6B6B6B", "F2F2F2", ["161616", "E4572E", "7A7A7A", "2E86AB", "B0B0B0"]),
    "night": ("12151C", "F2F4F8", "9BA5B5", "1E2430", ["5AA9FF", "4ED6B0", "FFC15E", "FF7B7B", "B79CFF"]),
}
W, H, M = 13.333, 7.5, 0.75


def _rgb(h):
    return RGBColor.from_string(h)


def _dark(h, k=0.55):
    return "".join(f"{int(int(h[i:i + 2], 16) * k):02X}" for i in (0, 2, 4))


class Deck:
    def __init__(self, title, subtitle="", theme="ocean", author="", notes="", **_):
        self.bg, self.ink, self.quiet, self.card, self.accents = THEMES.get(theme, THEMES["ocean"])
        self.accent = self.accents[0]
        self.name = title
        self.p = Presentation()
        self.p.slide_width, self.p.slide_height = Inches(W), Inches(H)
        self.p.core_properties.title = title
        self.p.core_properties.author = author
        s = self._slide(self.cover())
        self._box(s, 0, 0, 0.35, H, self.accent)
        self._box(s, W - 3.2, -1.2, 4.6, 4.6, self.accent, SH.OVAL)
        self._box(s, W - 1.9, 2.2, 2.6, 2.6, self.accents[1], SH.OVAL)
        self._title(s, title, M + 0.3, 2.1, 8.9, 2.3, 48, "FFFFFF", AN.BOTTOM)
        if subtitle:
            self._text(s, subtitle, M + 0.3, 4.6, 8.9, 1.2, 22, "DDE5EE")
        if author:
            self._text(s, author, M + 0.3, 6.5, 8.9, 0.5, 14, "DDE5EE")
        if notes:
            s.notes_slide.notes_text_frame.text = notes

    def cover(self):
        return "0B0E14" if self.bg == "12151C" else _dark(self.accent, 0.42) if self.accent != "161616" else "161616"

    # building blocks
    def _slide(self, bg=None):
        s = self.p.slides.add_slide(self.p.slide_layouts[5])
        s.background.fill.solid()
        s.background.fill.fore_color.rgb = _rgb(bg or self.bg)
        return s

    def _box(self, s, x, y, w, h, color, shape=SH.RECTANGLE):
        b = s.shapes.add_shape(shape, Inches(x), Inches(y), Inches(w), Inches(h))
        b.fill.solid()
        b.fill.fore_color.rgb = _rgb(color)
        b.line.fill.background()
        b.shadow.inherit = False
        if shape == SH.ROUNDED_RECTANGLE:
            b.adjustments[0] = min(0.5, 0.12 / min(w, h))
        return b

    @staticmethod
    def _fit(lines, w, h, size, least=11):
        """The largest size at which these lines fit the box."""
        while size > least:
            per = max(1, w * 72 / (size * 0.56) - 1)
            rows = sum(math.ceil(max(1, len(t)) / per) for t in lines)
            if (rows * 1.2 + (len(lines) - 1) * 0.45) * size / 72 <= h:
                break
            size -= 1
        return size

    def _fill(self, tf, lines, size, color, bold=False, align=None, gap=0.45, bullet=False):
        tf.word_wrap = True
        tf.margin_left = tf.margin_right = tf.margin_top = tf.margin_bottom = 0
        for i, t in enumerate(lines):
            q = tf.paragraphs[0] if i == 0 else tf.add_paragraph()
            if align is not None:
                q.alignment = align
            if i:
                q.space_before = Pt(size * gap)
            if bullet:
                pp = q._p.get_or_add_pPr()
                pp.set("marL", str(int(size * 12700 * 1.1)))
                pp.set("indent", str(-int(size * 12700 * 1.1)))
                c = pp.makeelement("{http://schemas.openxmlformats.org/drawingml/2006/main}buClr", {})
                c.append(c.makeelement("{http://schemas.openxmlformats.org/drawingml/2006/main}srgbClr", {"val": self.accent}))
                pp.append(c)
                pp.append(pp.makeelement("{http://schemas.openxmlformats.org/drawingml/2006/main}buChar", {"char": "•"}))
            head, sep, rest = t.partition(": ") if bullet else (t, "", "")
            parts = [(head + ":", True), (" " + rest, False)] if sep and len(head) < 32 else [(t, bold)]
            for text, b in parts:
                r = q.add_run()
                r.text = text
                r.font.size, r.font.bold, r.font.color.rgb = Pt(size), b, _rgb(color)
                r.font.name = "Calibri"

    def _text(self, s, text, x, y, w, h, size, color=None, bold=False, align=None, anchor=AN.TOP, bullet=False):
        lines = [str(t) for t in (text if isinstance(text, (list, tuple)) else [text])]
        b = s.shapes.add_textbox(Inches(x), Inches(y), Inches(w), Inches(h))
        self._fill(b.text_frame, lines, self._fit(lines, w - (0.3 if bullet else 0), h, size), color or self.ink, bold, align, bullet=bullet)
        b.text_frame.vertical_anchor = anchor
        return b

    def _title(self, s, text, x=M, y=0.5, w=W - 2 * M, h=0.95, size=32, color=None, anchor=AN.MIDDLE):
        t = s.shapes.title
        t.left, t.top, t.width, t.height = (Inches(v) for v in (x, y, w, h))
        self._fill(t.text_frame, [text], self._fit([text], w, h, size, 18), color or self.ink, True, AL.LEFT)
        t.text_frame.vertical_anchor = anchor

    def _page(self, title, notes=""):
        s = self._slide()
        self._title(s, title)
        self._box(s, M, 1.5, 0.9, 0.07, self.accent)
        self._text(s, str(len(self.p.slides)), W - M - 1, H - 0.5, 1, 0.3, 11, self.quiet, align=AL.RIGHT)
        self._text(s, self.name, M, H - 0.5, 8, 0.3, 11, self.quiet)
        if notes:
            s.notes_slide.notes_text_frame.text = notes
        return s

    def _strip(self, s, text, y=6.05):
        """A closing line under the content."""
        if text:
            self._box(s, M, y, 0.07, 0.6, self.accent)
            self._text(s, text, M + 0.25, y, W - 2 * M - 0.25, 0.6, 20, bold=True, anchor=AN.MIDDLE)

    # slides
    def section(self, title, subtitle="", notes="", **_):
        s = self._slide(self.cover())
        self._box(s, M, 2.55, 1.2, 0.1, self.accents[1])
        self._title(s, title, M, 2.8, W - 2 * M, 1.4, 42, "FFFFFF", AN.TOP)
        if subtitle:
            self._text(s, subtitle, M, 4.4, W - 2 * M, 1.2, 20, "DDE5EE")
        if notes:
            s.notes_slide.notes_text_frame.text = notes
        return s

    def bullets(self, title, points, takeaway="", notes="", **_):
        s = self._page(title, notes)
        wide = W - 2 * M if not takeaway else 7.6
        self._text(s, points, M, 1.95, wide, 4.6, 28, bullet=True)
        if takeaway:
            self._box(s, 8.95, 1.95, W - M - 8.95, 4.4, self.accent, SH.ROUNDED_RECTANGLE)
            self._text(s, takeaway, 9.25, 2.2, W - M - 9.55, 3.9, 24, "FFFFFF" if self.bg != "12151C" else "12151C", True, anchor=AN.MIDDLE)
        return s

    def cards(self, title, cards, takeaway="", notes="", **_):
        """cards: 2 to 6 of (heading, text or list of points)"""
        s = self._page(title, notes)
        n = len(cards)
        cols = n if n <= 4 else 3
        rows = math.ceil(n / cols)
        g = 0.3
        w, h = (W - 2 * M - g * (cols - 1)) / cols, ((4.75 if not takeaway else 3.9) - g * (rows - 1)) / rows
        self._strip(s, takeaway)
        size = 20 if rows == 1 else 17
        if rows == 1:
            # Only as tall as the fullest card needs.
            per = (w - 0.7) * 72 / (size * 0.56) - 1
            need = [sum(math.ceil(len(str(t)) / per) * 1.2 + 0.45 for t in (b if isinstance(b, (list, tuple)) else [b])) for _, b in cards]
            h = min(h, max(2.6, 1.75 + max(need) * size / 72))
        for i, (head, body) in enumerate(cards):
            x, y = M + (i % cols) * (w + g), 1.95 + (i // cols) * (h + g)
            self._box(s, x, y, w, h, self.card, SH.ROUNDED_RECTANGLE)
            self._box(s, x + 0.3, y + 0.3, 0.5, 0.07, self.accents[i % len(self.accents)])
            self._text(s, head, x + 0.3, y + 0.45, w - 0.6, 0.75, 21, bold=True)
            many = isinstance(body, (list, tuple))
            self._text(s, body, x + 0.3, y + 1.25, w - 0.6, h - 1.5, size, self.ink if many else self.quiet, bullet=many)
        return s

    def chart(self, title, kind, labels, series, takeaway="", unit="", notes="", **_):
        """kind: column, bar, line, area, pie, doughnut, stacked. series: {name: [numbers]}"""
        s = self._page(title, notes)
        if not isinstance(series, dict):
            series = {title: list(series)}
        d = CategoryChartData()
        d.categories = [str(x) for x in labels]
        for k, v in series.items():
            d.add_series(str(k), list(v))
        types = {"column": CT.COLUMN_CLUSTERED, "bar": CT.BAR_CLUSTERED, "line": CT.LINE_MARKERS, "area": CT.AREA, "pie": CT.PIE, "doughnut": CT.DOUGHNUT, "stacked": CT.COLUMN_STACKED}
        wide = W - 2 * M if not takeaway else 8.0
        c = s.shapes.add_chart(types.get(kind, CT.COLUMN_CLUSTERED), Inches(M), Inches(1.85), Inches(wide), Inches(4.95), d).chart
        c.font.size, c.font.color.rgb, c.font.name = Pt(14), _rgb(self.quiet), "Calibri"
        c.has_title = False
        unit = unit if len(unit) <= 4 else ""
        round_ = kind in ("pie", "doughnut")
        c.has_legend = round_ or len(series) > 1
        if c.has_legend:
            c.legend.position, c.legend.include_in_layout = (LP.RIGHT if round_ else LP.BOTTOM), False
        plot = c.plots[0]
        fmt = {"%": '0.##"%"', "$": '"$"#,##0.##', "€": '"€"#,##0.##'}.get(unit, '#,##0.##' + (f'" {unit}"' if unit else ""))
        if round_ or len(series) == 1:
            plot.has_data_labels = True
            plot.data_labels.show_value = True
            plot.data_labels.number_format, plot.data_labels.number_format_is_linked = fmt, False
            plot.data_labels.font.size = Pt(13)
            if kind in ("column", "bar"):
                plot.data_labels.position = DL.OUTSIDE_END
            elif kind == "line":
                plot.data_labels.position = DL.ABOVE
            if round_:
                plot.data_labels.font.color.rgb = _rgb("FFFFFF")
        if round_:
            for i in range(len(labels)):
                f = plot.series[0].points[i].format.fill
                f.solid()
                f.fore_color.rgb = _rgb(self.accents[i % len(self.accents)])
        else:
            for i, one in enumerate(plot.series):
                col = _rgb(self.accents[i % len(self.accents)])
                if kind == "line":
                    one.format.line.color.rgb, one.format.line.width, one.smooth = col, Pt(3), False
                    one.marker.format.fill.solid()
                    one.marker.format.fill.fore_color.rgb = col
                else:
                    one.format.fill.solid()
                    one.format.fill.fore_color.rgb = col
            if hasattr(plot, "gap_width") and kind != "area":
                try:
                    plot.gap_width = 60
                except Exception:
                    pass
            c.value_axis.major_gridlines.format.line.color.rgb = _rgb(self.card)
            c.value_axis.format.line.fill.background()
            c.value_axis.tick_labels.number_format, c.value_axis.tick_labels.number_format_is_linked = fmt, False
            c.category_axis.format.line.color.rgb = _rgb(self.quiet)
        if takeaway:
            self._box(s, 9.1, 1.95, W - M - 9.1, 4.4, self.card, SH.ROUNDED_RECTANGLE)
            self._box(s, 9.4, 2.25, 0.5, 0.07, self.accent)
            self._text(s, takeaway, 9.4, 2.5, W - M - 9.7, 3.6, 22, bold=True)
        return s

    def table(self, title, header, rows, takeaway="", notes="", **_):
        s = self._page(title, notes)
        n = len(rows) + 1
        room = 3.9 if takeaway else 4.7
        self._strip(s, takeaway)
        size = 18 if n <= 7 else 16 if n <= 8 else 13 if n <= 12 else 11
        g = s.shapes.add_table(n, len(header), Inches(M), Inches(1.95), Inches(W - 2 * M), Inches(min(room, 0.62 * n)))
        t = g.table
        long = [max([len(str(header[c]))] + [len(str(r[c])) if c < len(r) else 0 for r in rows]) + 4 for c in range(len(header))]
        for c, k in enumerate(long):
            t.columns[c].width = Inches((W - 2 * M) * min(k, 40) / sum(min(k, 40) for k in long))
        for i, row in enumerate([header] + list(rows)):
            for c in range(len(header)):
                cell = t.cell(i, c)
                cell.fill.solid()
                cell.fill.fore_color.rgb = _rgb(self.accent if i == 0 else self.card if i % 2 == 0 else self.bg)
                cell.vertical_anchor = AN.MIDDLE
                v = str(row[c]) if c < len(row) else ""
                self._fill(cell.text_frame, [v], size, ("FFFFFF" if self.bg != "12151C" else "12151C") if i == 0 else self.ink, i == 0)
                cell.margin_left = cell.margin_right = Inches(0.12)
        return s

    def timeline(self, title, events, takeaway="", notes="", **_):
        """events: 3 to 6 of (when, what)"""
        s = self._page(title, notes)
        n = len(events)
        self._strip(s, takeaway)
        w = (W - 2 * M) / n
        self._box(s, M, 3.18, W - 2 * M, 0.06, self.quiet)
        for i, (when, what) in enumerate(events):
            x = M + i * w
            self._box(s, x, 3.03, 0.36, 0.36, self.accents[i % len(self.accents)], SH.OVAL)
            self._text(s, when, x, 2.2, w - 0.25, 0.7, 26, bold=True, anchor=AN.BOTTOM)
            self._text(s, what, x, 3.65, w - 0.3, 2.3, 20, self.quiet)
        return s

    def big(self, title, number, text="", takeaway="", notes="", **_):
        if len(str(number)) > 16 and len(str(text)) < len(str(number)):
            number, text = title, number
        if str(title).strip() == str(number).strip():
            title, text = text, ""
        s = self._page(title, notes)
        self._text(s, number, M, 2.1, W - 2 * M, 2.1, 110, self.accent, True, anchor=AN.MIDDLE)
        self._text(s, text, M, 4.4, 9.5, 1.5, 24, self.quiet)
        self._strip(s, takeaway)
        return s

    def quote(self, text, who="", notes="", **_):
        s = self._slide(self.cover())
        self._box(s, M, 1.5, 1.2, 0.1, self.accents[1])
        self._title(s, text.strip('"“”'), M, 1.8, W - 2 * M, 3.4, 36, "FFFFFF", AN.TOP)
        if who:
            self._text(s, who, M, 5.5, W - 2 * M, 0.6, 20, "DDE5EE")
        if notes:
            s.notes_slide.notes_text_frame.text = notes
        return s

    def save(self, path="result.pptx"):
        self.p.save(path)
