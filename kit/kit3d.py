"""Short words for modelling in Blender. Units are metres, z is up, `at` is the centre of the object."""
import math
import random
import bpy
import bmesh
from mathutils import Matrix, Vector, Euler

NAMED = {"red": "C0302B", "green": "3E8E41", "blue": "2B66C0", "yellow": "F2C230", "orange": "E8792B", "white": "F2F2EE", "black": "1A1A1C", "grey": "808488", "gray": "808488", "brown": "7A4B2A", "pink": "E88BA8", "purple": "7A4FB0", "gold": "D9A441", "silver": "C8CCD0", "wood": "8A5A33", "stone": "8D8A84", "glass": "DCEBF2", "grass": "5C8F3A", "water": "3A86B8", "skin": "E0AC86", "sand": "D9C08C"}
_mats = {}


def rgb(c):
    if isinstance(c, (tuple, list)):
        return tuple(float(v) for v in c[:3])
    h = NAMED.get(str(c).lower(), str(c)).lstrip("#")
    if len(h) == 3:
        h = "".join(x * 2 for x in h)
    try:
        v = [int(h[i:i + 2], 16) / 255 for i in (0, 2, 4)]
    except ValueError:
        v = [0.5, 0.5, 0.5]
    return tuple(x / 12.92 if x <= 0.04045 else ((x + 0.055) / 1.055) ** 2.4 for x in v)


def mat(color, metal=0.0, rough=0.5, glow=0.0, glass=False, **_):
    """A material. color: "#rrggbb" or a name. glow: light strength."""
    if isinstance(color, bpy.types.Material):
        return color
    key = (str(color), metal, rough, glow, glass)
    if key in _mats:
        return _mats[key]
    m = bpy.data.materials.new(str(color))
    if m.node_tree is None:
        m.use_nodes = True
    b = next(n for n in m.node_tree.nodes if n.type == "BSDF_PRINCIPLED")
    c = (*rgb(color), 1)
    b.inputs["Base Color"].default_value = c
    b.inputs["Metallic"].default_value = metal
    b.inputs["Roughness"].default_value = 0.05 if glass else rough
    if glass or color == "glass":
        b.inputs["Transmission Weight"].default_value = 0.95
    if glow:
        b.inputs["Emission Color"].default_value = c
        b.inputs["Emission Strength"].default_value = glow
    m.diffuse_color = c
    _mats[key] = m
    return m


def _done(o, name, m, at, rot, smooth=False, bevel=0):
    if not isinstance(bevel, (int, float)):
        bevel = 0
    if name:
        o.name = name
    if isinstance(rot, (int, float)):
        # A bevel that slipped into the place of the rotation.
        rot, bevel = (0, 0, 0), rot if rot < 1 else 0
    o.location = at
    o.rotation_euler = [math.radians(a) for a in rot]
    if m is not None:
        o.data.materials.clear()
        o.data.materials.append(mat(m))
    if smooth:
        for p in o.data.polygons:
            p.use_smooth = True
        e = o.modifiers.new("Sharp edges", "EDGE_SPLIT")
        e.split_angle = math.radians(40)
    if bevel:
        b = o.modifiers.new("Bevel", "BEVEL")
        b.width, b.segments, b.limit_method = bevel, 3, "ANGLE"
    return o


def _mesh(bm, name):
    me = bpy.data.meshes.new(name or "Part")
    bmesh.ops.recalc_face_normals(bm, faces=bm.faces)
    bm.to_mesh(me)
    bm.free()
    o = bpy.data.objects.new(name or "Part", me)
    bpy.context.scene.collection.objects.link(o)
    return o


def box(size=(1, 1, 1), at=(0, 0, 0), m="grey", rot=(0, 0, 0), bevel=0.0, name=None, **_):
    bm = bmesh.new()
    bmesh.ops.create_cube(bm, size=1)
    bmesh.ops.scale(bm, vec=Vector(size), verts=bm.verts)
    return _done(_mesh(bm, name or "Box"), name, m, at, rot, bevel=bevel)


def cylinder(r=0.5, h=1, at=(0, 0, 0), m="grey", rot=(0, 0, 0), top=None, sides=48, bevel=0.0, name=None, **_):
    """Upright. top: a different radius at the top; top=0 makes a cone."""
    bm = bmesh.new()
    bmesh.ops.create_cone(bm, cap_ends=True, segments=sides, radius1=r, radius2=r if top is None else top, depth=h)
    return _done(_mesh(bm, name or "Cylinder"), name, m, at, rot, smooth=sides > 12, bevel=bevel)


def cone(r=0.5, h=1, at=(0, 0, 0), m="grey", rot=(0, 0, 0), sides=48, name=None, **_):
    return cylinder(r, h, at, m, rot, 0, sides, 0, name or "Cone")


def ball(r=0.5, at=(0, 0, 0), m="grey", scale=(1, 1, 1), rot=(0, 0, 0), name=None, **_):
    bm = bmesh.new()
    bmesh.ops.create_uvsphere(bm, u_segments=40, v_segments=24, radius=r)
    bmesh.ops.scale(bm, vec=Vector(scale), verts=bm.verts)
    return _done(_mesh(bm, name or "Ball"), name, m, at, rot, smooth=True)


def ring(r=0.5, thick=0.1, at=(0, 0, 0), m="grey", rot=(0, 0, 0), name=None, **_):
    """A torus lying flat."""
    pts = [(r + thick * math.cos(a), thick * math.sin(a)) for a in (i * math.tau / 16 for i in range(17))]
    return lathe(pts, at, m, rot, name=name or "Ring")


def lathe(profile, at=(0, 0, 0), m="grey", rot=(0, 0, 0), bevel=0.0, name=None, **_):
    """Spins a profile of (radius, height) points round the z axis: vases, cups, wheels, lamps."""
    n, bm = 48, bmesh.new()
    rows = [[bm.verts.new((r * math.cos(i * math.tau / n), r * math.sin(i * math.tau / n), z)) for i in range(n)] for r, z in profile]
    for a, b in zip(rows, rows[1:]):
        for i in range(n):
            bm.faces.new((a[i], a[(i + 1) % n], b[(i + 1) % n], b[i]))
    bmesh.ops.remove_doubles(bm, verts=bm.verts, dist=1e-5)
    return _done(_mesh(bm, name or "Lathe"), name, m, at, rot, smooth=True, bevel=bevel)


def extrude(outline, h=1, at=(0, 0, 0), m="grey", rot=(0, 0, 0), bevel=0.0, name=None, **_):
    """Raises a flat outline of (x, y) points by h, from z=0 upward: walls, gears, letters, roofs."""
    bm = bmesh.new()
    f = bm.faces.new([bm.verts.new((x, y, 0)) for x, y in outline])
    up = bmesh.ops.extrude_face_region(bm, geom=[f])
    bmesh.ops.translate(bm, vec=(0, 0, h), verts=[v for v in up["geom"] if isinstance(v, bmesh.types.BMVert)])
    return _done(_mesh(bm, name or "Extrusion"), name, m, at, rot, bevel=bevel)


def roof(size=(4, 3, 1.5), at=(0, 0, 0), m="C0302B", rot=(0, 0, 0), name=None, **_):
    """A gable roof with its ridge along x. `at` is the centre of its underside."""
    x, y, z = size[0] / 2, size[1] / 2, size[2]
    bm = bmesh.new()
    v = [bm.verts.new(p) for p in ((-x, -y, 0), (x, -y, 0), (x, y, 0), (-x, y, 0), (-x, 0, z), (x, 0, z))]
    for f in ((3, 2, 1, 0), (0, 1, 5, 4), (2, 3, 4, 5), (1, 2, 5), (3, 0, 4)):
        bm.faces.new([v[i] for i in f])
    return _done(_mesh(bm, name or "Roof"), name, m, at, rot)


def tube(points, r=0.05, m="grey", closed=False, name=None, **_):
    """A smooth round pipe through points: legs, cables, handles, branches, arms, tails."""
    c = bpy.data.curves.new(name or "Tube", "CURVE")
    c.dimensions, c.bevel_depth, c.bevel_resolution, c.use_fill_caps = "3D", r, 6, True
    s = c.splines.new("BEZIER" if len(points) > 2 else "POLY")
    pts = s.bezier_points if len(points) > 2 else s.points
    pts.add(len(points) - 1)
    for p, q in zip(pts, points):
        if len(points) > 2:
            p.co, p.handle_left_type, p.handle_right_type = q, "AUTO", "AUTO"
        else:
            p.co = (*q, 1)
    s.use_cyclic_u = closed
    o = bpy.data.objects.new(name or "Tube", c)
    bpy.context.scene.collection.objects.link(o)
    c.materials.append(mat(m))
    return o


def text3d(words, size=0.5, at=(0, 0, 0), m="white", rot=(90, 0, 0), depth=0.03, name=None, **_):
    c = bpy.data.curves.new(name or "Text", "FONT")
    c.body, c.size, c.extrude, c.align_x, c.align_y = words, size, depth, "CENTER", "CENTER"
    o = bpy.data.objects.new(name or "Text", c)
    bpy.context.scene.collection.objects.link(o)
    return _done(o, name, m, at, rot)


def copy(o, at=None, rot=None, scale=None, **_):
    """Another one of the same thing. Give what differs."""
    n = o.copy()
    bpy.context.scene.collection.objects.link(n)
    if at is not None:
        n.location = at
    if rot is not None:
        n.rotation_euler = [math.radians(a) for a in rot]
    if scale is not None:
        n.scale = scale if isinstance(scale, (tuple, list)) else (scale,) * 3
    return n


def around(o, n, r, center=(0, 0, 0), **_):
    """n copies in a circle in the xy plane, each turned outward. The original is the first."""
    base = o.rotation_euler.z
    out = [o] + [copy(o) for _ in range(n - 1)]
    for i, c in enumerate(out):
        a = i * math.tau / n
        c.location = (center[0] + r * math.cos(a), center[1] + r * math.sin(a), center[2])
        c.rotation_euler.z = base + a
    return out


def cut(o, tool, **_):
    """Cuts the shape of `tool` out of `o`: windows, doors, holes."""
    b = o.modifiers.new("Cut", "BOOLEAN")
    b.operation, b.object, b.solver = "DIFFERENCE", tool, "EXACT"
    tool.hide_render = True
    tool.hide_viewport = False
    tool.display_type = "WIRE"
    tool["cutter"] = True
    return o


def group(objects, at=(0, 0, 0), rot=(0, 0, 0), scale=1.0, name="Group", **_):
    """Moves, turns and scales many objects as one."""
    e = bpy.data.objects.new(name, None)
    bpy.context.scene.collection.objects.link(e)
    for o in objects:
        if o.parent is None:
            o.parent = e
    e.location, e.rotation_euler, e.scale = at, [math.radians(a) for a in rot], (scale,) * 3
    return e


def animate(o, frames, **_):
    """frames: {frame: {"at": (x, y, z), "rot": (degrees), "scale": s}}"""
    for f, d in sorted(frames.items()):
        for k, path in (("at", "location"), ("rot", "rotation_euler"), ("scale", "scale")):
            if k in d:
                v = d[k]
                v = [math.radians(a) for a in v] if k == "rot" else v if isinstance(v, (tuple, list)) else (v,) * 3
                setattr(o, path, v)
                o.keyframe_insert(path, frame=f)
        bpy.context.scene.frame_end = max(f, 2)


def sky(color="#bcd7ee", strength=1.0, **_):
    w = bpy.context.scene.world or bpy.data.worlds.new("World")
    bpy.context.scene.world = w
    if w.node_tree is None:
        w.use_nodes = True
    b = next(n for n in w.node_tree.nodes if n.type == "BACKGROUND")
    b.inputs[0].default_value, b.inputs[1].default_value = (*rgb(color), 1), strength
    w["set"] = True


def ground(color="#c9cbc8", size=None, at_z=0.0, **_):
    o = box((size or 200, size or 200, 0.02), (0, 0, at_z - 0.01), mat(color, rough=0.9), name="Ground")
    o["ground"] = True
    return o


def camera(at, look_at=(0, 0, 0), lens=50, **_):
    c = bpy.data.cameras.new("Camera")
    o = bpy.data.objects.new("Camera", c)
    bpy.context.scene.collection.objects.link(o)
    c.lens = lens
    o.location = at
    o.rotation_euler = (Vector(look_at) - Vector(at)).to_track_quat("-Z", "Y").to_euler()
    bpy.context.scene.camera = o
    return o


def light(at, power=500, color="white", size=1.0, **_):
    d = bpy.data.lights.new("Light", "AREA")
    d.energy, d.color, d.size = power, rgb(color), size
    o = bpy.data.objects.new("Light", d)
    bpy.context.scene.collection.objects.link(o)
    o.location = at
    o.rotation_euler = (-Vector(at)).to_track_quat("-Z", "Y").to_euler()
    return o


def sun(strength=3.0, rot=(50, 0, 35), color="white", **_):
    d = bpy.data.lights.new("Sun", "SUN")
    d.energy, d.color, d.angle = strength, rgb(color), 0.05
    o = bpy.data.objects.new("Sun", d)
    bpy.context.scene.collection.objects.link(o)
    o.rotation_euler = [math.radians(a) for a in rot]
    return o
