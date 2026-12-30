"""Runs a generated script, tidies spreadsheets as they are saved, and checks their formulas."""
import datetime
import glob
import os
import shutil
import subprocess
import sys
import traceback

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
script = sys.argv[1]


def tidy(wb):
    from openpyxl.styles import Alignment, Font, PatternFill
    from openpyxl.utils import get_column_letter
    for ws in wb.worksheets:
        head = [c for c in ws[1] if c.value is not None] if ws.max_row > 1 else []
        if len(head) > 1 and all(isinstance(c.value, str) and not c.value.startswith("=") for c in head):
            for c in head:
                c.font = Font(bold=True, color="FFFFFF")
                c.fill = PatternFill("solid", fgColor="1F5C8B")
                c.alignment = Alignment(vertical="center", wrap_text=True)
            ws.freeze_panes = ws.freeze_panes or "A2"
            for row in ws.iter_rows(min_row=2):
                if isinstance(row[0].value, str) and row[0].value.strip().lower().startswith(("total", "sum", "balance")):
                    for c in row:
                        if c.value is not None:
                            c.font = Font(bold=True)
        for col in ws.iter_cols():
            longest = 0
            for c in col:
                if isinstance(c.value, (datetime.date, datetime.datetime)) and c.number_format == "General":
                    c.number_format = "yyyy-mm-dd"
                if c.value is not None and c.coordinate not in ws.merged_cells:
                    longest = max(longest, 11 if str(c.value).startswith("=") else len(str(c.value)))
            letter = get_column_letter(col[0].column)
            if longest and letter not in ws.column_dimensions:
                ws.column_dimensions[letter].width = min(max(longest + 3, 9), 48)


try:
    import openpyxl
    plain = openpyxl.Workbook.save

    def save(self, filename):
        try:
            tidy(self)
        except Exception:
            pass
        plain(self, filename)

    openpyxl.Workbook.save = save
except ImportError:
    openpyxl = None

before = set(os.listdir("."))
try:
    exec(compile(open(script).read(), "script.py", "exec"), {"__name__": "__main__", "__file__": "script.py"})
except SystemExit:
    pass
except BaseException:
    # Only the lines of the script itself help to repair it.
    kind, value, tb = sys.exc_info()
    while tb and tb.tb_frame.f_code.co_filename != "script.py":
        tb = tb.tb_next
    traceback.print_exception(kind, value, tb)
    sys.exit(3)

if not glob.glob("result.*"):
    made = sorted((f for f in set(os.listdir(".")) - before if f.endswith((".pptx", ".docx", ".xlsx", ".wav", ".gif", ".png", ".svg", ".csv", ".txt"))), key=os.path.getmtime)
    if not made:
        print("Error: the script saved no file", file=sys.stderr)
        sys.exit(3)
    os.rename(made[-1], "result" + os.path.splitext(made[-1])[1])

if os.path.exists("result.xlsx") and openpyxl and shutil.which("soffice"):
    # Calculated once, so that a broken formula is found here and not by the user.
    os.mkdir("calc")
    subprocess.run(["soffice", "--headless", "--convert-to", "xlsx", "--outdir", "calc", "result.xlsx"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=90)
    if os.path.exists("calc/result.xlsx"):
        bad = []
        want = openpyxl.load_workbook("result.xlsx")
        for ws in openpyxl.load_workbook("calc/result.xlsx", data_only=True).worksheets:
            for row in ws.iter_rows():
                for c in row:
                    if isinstance(c.value, str) and c.value.startswith(("#", "Err:")) and str(want[ws.title][c.coordinate].value).startswith("="):
                        bad.append(f"{ws.title}!{c.coordinate} {want[ws.title][c.coordinate].value} gives {c.value}")
        if bad:
            print("Error: these formulas fail: " + "; ".join(bad[:12]), file=sys.stderr)
            sys.exit(3)
