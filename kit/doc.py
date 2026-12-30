"""Word documents with a clean look."""
from docx import Document
from docx.enum.table import WD_TABLE_ALIGNMENT
from docx.oxml import OxmlElement
from docx.oxml.ns import qn
from docx.shared import Cm, Pt, RGBColor


class Doc:
    def __init__(self, title="", subtitle="", accent="0B6FB8"):
        self.d, self.accent = Document(), accent.lstrip("#")
        col = RGBColor.from_string(self.accent)
        for s in self.d.sections:
            s.page_width, s.page_height = Cm(21), Cm(29.7)
            s.left_margin = s.right_margin = Cm(2.3)
            s.top_margin = s.bottom_margin = Cm(2.2)
        st = self.d.styles
        st["Normal"].font.name, st["Normal"].font.size = "Calibri", Pt(11)
        st["Normal"].paragraph_format.space_after = Pt(8)
        st["Normal"].paragraph_format.line_spacing = 1.15
        for n, z in (("Title", 28), ("Heading 1", 17), ("Heading 2", 13), ("Heading 3", 11)):
            st[n].font.name, st[n].font.size, st[n].font.bold, st[n].font.color.rgb = "Calibri", Pt(z), True, col
            f = st[n].element.rPr.rFonts
            for a in ("asciiTheme", "hAnsiTheme", "eastAsiaTheme", "cstheme"):
                f.attrib.pop(qn("w:" + a), None)
            f.set(qn("w:ascii"), "Calibri")
            f.set(qn("w:hAnsi"), "Calibri")
        self.d.core_properties.title = title
        if title:
            self.d.add_paragraph(title, style="Title")
        if subtitle:
            p = self.d.add_paragraph()
            r = p.add_run(subtitle)
            r.font.size, r.font.color.rgb = Pt(13), RGBColor(0x66, 0x70, 0x7A)

    def _runs(self, p, text):
        for i, part in enumerate(str(text).split("**")):
            if part:
                p.add_run(part).bold = i % 2 == 1
        return p

    def heading(self, text, level=1):
        return self.d.add_heading(text, level)

    def para(self, text):
        """**double stars** make bold"""
        return self._runs(self.d.add_paragraph(), text)

    def bullets(self, items):
        for t in items:
            self._runs(self.d.add_paragraph(style="List Bullet"), t).paragraph_format.space_after = Pt(3)

    def numbered(self, items):
        for i, t in enumerate(items, 1):
            p = self._runs(self.d.add_paragraph(), f"{i}.\t{t}")
            p.paragraph_format.left_indent, p.paragraph_format.first_line_indent = Cm(0.9), Cm(-0.9)
            p.paragraph_format.tab_stops.add_tab_stop(Cm(0.9))
            p.paragraph_format.space_after = Pt(3)

    def table(self, header, rows):
        t = self.d.add_table(rows=1, cols=len(header), style="Table Grid")
        t.alignment = WD_TABLE_ALIGNMENT.CENTER
        for c, h in zip(t.rows[0].cells, header):
            r = c.paragraphs[0].add_run(str(h))
            r.bold, r.font.color.rgb = True, RGBColor(255, 255, 255)
            sh = OxmlElement("w:shd")
            sh.set(qn("w:val"), "clear")
            sh.set(qn("w:fill"), self.accent)
            c._tc.get_or_add_tcPr().append(sh)
        for row in rows:
            for c, v in zip(t.add_row().cells, row):
                self._runs(c.paragraphs[0], v)
        for row in t.rows:
            for c in row.cells:
                c.paragraphs[0].paragraph_format.space_after = Pt(2)
        self.d.add_paragraph()

    def picture(self, path, width_cm=15):
        self.d.add_picture(path, width=Cm(width_cm))

    def page_break(self):
        self.d.add_page_break()

    def save(self, path="result.docx"):
        self.d.save(path)
