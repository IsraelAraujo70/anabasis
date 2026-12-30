# Bakes the bust of the hero: what a light needs to know about each point.
#
#   blender -b --factory-startup -P sculpture/herakles.py -- herakles.stl sheet.png [scale]
#
# The scan is KAS701 of Statens Museum for Kunst, in the public domain:
# https://commons.wikimedia.org/wiki/File:Ubekendt,_Herakles_fra_statue_af_Herakles_Farnese_typen,_,_KAS701,_Statens_Museum_for_Kunst,_3D_model.stl
#
# The image is a 2 x 2 sheet of the same view, which src/scripts/bust.ts lights again as the pointer moves.
# The one of the site is this sheet at 768 x 837 a quarter, as a WebP of quality 90:
#   normal (xyz)                       | material, ambient occlusion, how close the surface is
#   shadow of a low light from the     | shadow of a high light from the
#   left, the middle and the right     | left, the middle and the right
import math, os, sys, tempfile
import bpy, numpy as np
from mathutils import Vector

args = sys.argv[sys.argv.index('--') + 1:]
src, out, scale = args[0], args[1], int(args[2]) if len(args) > 2 else 2
W, H = 512 * scale, 558 * scale
YAW, SPAN, AT = -0.95, 1.62, (0.03, 0.29)  # the turn, the height of the view and its centre

bpy.ops.wm.read_factory_settings(use_empty=True)
bpy.ops.wm.stl_import(filepath=src)
bust = bpy.context.selected_objects[0]
bpy.context.view_layer.objects.active = bust
bpy.ops.object.mode_set(mode='EDIT')
bpy.ops.mesh.select_all(action='SELECT')
bpy.ops.mesh.remove_doubles(threshold=1e-5)
bpy.ops.object.mode_set(mode='OBJECT')
bpy.ops.object.shade_smooth()
box = [Vector(b) for b in bust.bound_box]
low, high = Vector(map(min, *box)), Vector(map(max, *box))
size, middle = 2 / max(high - low), (low + high) / 2
for v in bust.data.vertices:
    v.co = (v.co - middle) * size
bust.rotation_euler.z = YAW

scene = bpy.context.scene
scene.render.engine = 'CYCLES'
scene.cycles.device = 'CPU'
scene.cycles.use_denoising = False
scene.cycles.max_bounces = 0
scene.render.resolution_x, scene.render.resolution_y = W, H
scene.render.film_transparent = True
scene.render.image_settings.file_format = 'OPEN_EXR'
scene.render.image_settings.color_depth = '32'
scene.view_settings.view_transform = 'Raw'
eye = bpy.data.objects.new('eye', bpy.data.cameras.new('eye'))
scene.collection.objects.link(eye)
scene.camera = eye
eye.data.type = 'ORTHO'
eye.data.ortho_scale = SPAN  # of the longer side, the height
eye.location = (AT[0], -6, AT[1])
eye.rotation_euler = (math.pi / 2, 0, 0)

material = bpy.data.materials.new('m')
material.use_nodes = True
bust.data.materials.clear()
bust.data.materials.append(material)
nodes, links = material.node_tree.nodes, material.node_tree.links


def shot(samples):
    """Renders and returns the picture as H x W x 4, the first row at the top."""
    scene.cycles.samples = samples
    path = os.path.join(tempfile.mkdtemp(), 'p.exr')
    scene.render.filepath = path
    bpy.ops.render.render(write_still=True)
    image = bpy.data.images.load(path)
    image.colorspace_settings.name = 'Non-Color'
    data = np.empty(W * H * 4, np.float32)
    image.pixels.foreach_get(data)
    return data.reshape(H, W, 4)[::-1]


def glow(source):
    nodes.clear()
    end, light = nodes.new('ShaderNodeOutputMaterial'), nodes.new('ShaderNodeEmission')
    links.new(light.outputs[0], end.inputs[0])
    links.new(source(), light.inputs[0])


def positive(name):
    def make():
        geometry, move = nodes.new('ShaderNodeNewGeometry'), nodes.new('ShaderNodeVectorMath')
        move.operation = 'MULTIPLY_ADD'
        move.inputs[1].default_value = (.5, .5, .5) if name == 'Normal' else (.25, .25, .25)
        move.inputs[2].default_value = (.5, .5, .5)
        links.new(geometry.outputs[name], move.inputs[0])
        return move.outputs[0]
    return make


def occlusion():
    node = nodes.new('ShaderNodeAmbientOcclusion')
    node.samples = 8
    node.inputs['Distance'].default_value = .28
    return node.outputs['AO']


def whole(picture):
    """Undoes the coverage of the edges."""
    return picture[..., :3] / np.maximum(picture[..., 3:], 1e-3)


glow(positive('Normal'))
first = shot(16)
solid = first[..., 3] > .5
world = whole(first) * 2 - 1
normal = np.stack([world[..., 0], world[..., 2], -world[..., 1]], -1)  # as the camera sees it
normal /= np.maximum(np.linalg.norm(normal, axis=-1, keepdims=True), 1e-6)
glow(positive('Position'))
near = whole(shot(4))[..., 1]
near = (near[solid].max() - near) / np.ptp(near[solid])
glow(occlusion)
open_ = whole(shot(24))[..., 0]

nodes.clear()
end, matte = nodes.new('ShaderNodeOutputMaterial'), nodes.new('ShaderNodeBsdfDiffuse')
matte.inputs[0].default_value = (1, 1, 1, 1)
links.new(matte.outputs[0], end.inputs[0])


def shadows(y):
    """Three suns in one picture, one for each channel."""
    suns, towards = [], []
    for i, x in enumerate((-1.15, 0, 1.15)):
        d = np.array([x, y, .75]) / np.linalg.norm([x, y, .75])
        sun = bpy.data.lights.new('s', 'SUN')
        sun.energy, sun.angle = math.pi, math.radians(5)
        sun.color = [1.0 if k == i else 0.0 for k in range(3)]
        lamp = bpy.data.objects.new('s', sun)
        lamp.rotation_euler = Vector((d[0], -d[2], d[1])).to_track_quat('Z', 'Y').to_euler()
        scene.collection.objects.link(lamp)
        suns.append(lamp)
        towards.append(d)
    lit = whole(shot(64))
    for lamp in suns:
        bpy.data.objects.remove(lamp)
    # What reaches a white wall, over what would reach it with nothing in the way.
    return lit / np.maximum(normal @ np.array(towards).T, .06)


low_, high_ = shadows(.12), shadows(1.05)
sheet = np.zeros((H * 2, W * 2, 3), np.float32)
sheet[:H, :W] = np.where(solid[..., None], normal * .5 + .5, (.5, .5, 1))
sheet[:H, W:] = np.stack([np.full((H, W), 3 / 5), open_, near], -1) * solid[..., None]
sheet[H:, :W] = low_ * solid[..., None]
sheet[H:, W:] = high_ * solid[..., None]

image = bpy.data.images.new('sheet', W * 2, H * 2)
image.colorspace_settings.name = 'Non-Color'
pixels = np.ones((H * 2, W * 2, 4), np.float32)
pixels[..., :3] = np.clip(sheet, 0, 1)
image.pixels.foreach_set(pixels[::-1].ravel())
image.file_format = 'PNG'
image.filepath_raw = os.path.abspath(out)
image.save()
print('sheet', W * 2, H * 2, 'solid', round(float(solid.mean()), 3), 'materials', np.unique(np.round(sheet[:H, W:, 0] * 255)))
