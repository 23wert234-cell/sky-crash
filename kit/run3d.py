"""Runs a modelling script inside Blender, then lights, frames, saves and previews the scene."""
import math
import os
import sys
import traceback

here = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, here)
script, out = sys.argv[sys.argv.index("--") + 1:][:2]
import bpy
from mathutils import Vector

for o in list(bpy.data.objects):
    bpy.data.objects.remove(o)
import kit3d

code = open(script).read()
try:
    exec(compile(code, "script.py", "exec"), {**{k: v for k, v in vars(kit3d).items() if not k.startswith("__")}, "__name__": "__main__"})
except BaseException:
    traceback.print_exc()
    sys.exit(3)

sc = bpy.context.scene
bpy.context.view_layer.update()
deps = bpy.context.evaluated_depsgraph_get()
lo, hi = Vector((1e9,) * 3), Vector((-1e9,) * 3)
parts = 0
for o in sc.objects:
    if o.type not in ("MESH", "CURVE", "FONT", "SURFACE", "META") or o.get("ground") or o.get("cutter") or o.hide_render:
        continue
    e = o.evaluated_get(deps)
    # The bounding box of a curve includes its handles, so measure the surface itself.
    me = e.to_mesh()
    if not me or not me.vertices:
        continue
    box = [e.matrix_world @ v.co for v in me.vertices]
    e.to_mesh_clear()
    size = max((max(p[i] for p in box) - min(p[i] for p in box)) for i in range(3))
    if o.name.lower().startswith(("ground", "floor", "plane")) and size > 15:
        o["ground"] = True
        continue
    parts += 1
    for p in box:
        lo = Vector(map(min, lo, p))
        hi = Vector(map(max, hi, p))
if not parts:
    print("Error: the script made no objects", file=sys.stderr)
    sys.exit(3)
mid, r = (lo + hi) / 2, max((hi - lo).length / 2, 0.01)
print(f"scene: {parts} objects, from ({lo.x:.2f}, {lo.y:.2f}, {lo.z:.2f}) to ({hi.x:.2f}, {hi.y:.2f}, {hi.z:.2f})")

if not (sc.world and sc.world.get("set")):
    kit3d.sky("#d5e2ee", 0.7)
if not any(o.type == "LIGHT" for o in sc.objects):
    kit3d.sun(3.0)
if not any(o.get("ground") for o in sc.objects) and lo.z > -0.05 * r:
    kit3d.ground("#cfd2d0", max(200, r * 40), lo.z)


def look(direction):
    d = Vector(direction).normalized()
    c = kit3d.camera(mid + d * r * 4.5, mid, 50)
    c.data.clip_end = r * 200 + 1000
    return c


sc.render.engine = "CYCLES"
sc.cycles.device, sc.cycles.samples, sc.cycles.use_denoising = "CPU", 24, True
sc.cycles.max_bounces = 5
sc.render.resolution_x, sc.render.resolution_y = 960, 640
sc.render.image_settings.file_format = "PNG"
sc.view_settings.view_transform = "AgX"
sc.frame_set(1)
own = sc.camera
main = own or look((0.75, -1.0, 0.55))
sc.camera = main
for name, cam in (("preview.png", main), ("preview2.png", look((-0.9, -0.6, 0.9)))):
    sc.camera = cam
    sc.render.filepath = os.path.join(out, name)
    if name != "preview.png":
        sc.cycles.samples = 10
        sc.render.resolution_percentage = 60
    bpy.ops.render.render(write_still=True)
    if cam is not main:
        bpy.data.objects.remove(cam)
sc.camera = main
# What the user gets: a full-size picture on F12, and the model in colour when the file opens.
sc.cycles.samples, sc.render.resolution_percentage = 128, 100
sc.render.resolution_x, sc.render.resolution_y = 1920, 1280
sc.render.filepath = "//render.png"
for s in bpy.data.screens:
    for a in s.areas:
        if a.type == "VIEW_3D":
            v = a.spaces[0]
            v.shading.type = "MATERIAL"
            v.clip_end = r * 200 + 1000
            v.region_3d.view_perspective = "CAMERA"
bpy.ops.wm.save_as_mainfile(filepath=os.path.join(out, "result.blend"), compress=True)
