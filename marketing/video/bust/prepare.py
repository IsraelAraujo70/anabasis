# blender -b --factory-startup -P prepare.py -- herakles.stl OUT_DIR
# Cleans the scan, centres it in a box of side 2 and writes OUT_DIR/herakles.glb.
import bpy,sys
from mathutils import Vector
src,out=sys.argv[sys.argv.index('--')+1:]
bpy.ops.wm.read_factory_settings(use_empty=True)
bpy.ops.wm.stl_import(filepath=src)
o=bpy.context.selected_objects[0]; bpy.context.view_layer.objects.active=o
bpy.ops.object.mode_set(mode='EDIT'); bpy.ops.mesh.select_all(action='SELECT')
bpy.ops.mesh.remove_doubles(threshold=1e-5); bpy.ops.object.mode_set(mode='OBJECT')
print('TRIS',len(o.data.polygons),'DIM',tuple(o.dimensions))
if len(o.data.polygons)>300000:
    m=o.modifiers.new('d','DECIMATE'); m.ratio=300000/len(o.data.polygons); bpy.ops.object.modifier_apply(modifier='d')
bpy.ops.object.shade_smooth()
c=[Vector(b) for b in o.bound_box]; lo=Vector(map(min,*c)); hi=Vector(map(max,*c))
s=2/max(hi-lo); mid=(lo+hi)/2
for v in o.data.vertices: v.co=(v.co-mid)*s
o.data.update()
bpy.ops.export_scene.gltf(filepath=out+'/herakles.glb',export_format='GLB',use_selection=True)
