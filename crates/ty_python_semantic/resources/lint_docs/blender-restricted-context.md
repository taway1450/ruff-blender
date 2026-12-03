## What it does

Reports a read of `bpy.context` or `bpy.data` in code that runs while Blender imports an add-on (or
a module in a `startup` folder) and runs its `register()`: the module-level code of the add-on's
modules and of the modules they import, its class bodies, and the functions all of these and
`register()` call. It reports a member of `bpy.context` other than `window_manager` and
`preferences`, any member of `bpy.data`, and `bpy.context` or `bpy.data` bound to a module-level
name or a class attribute then (`C = bpy.context`, `from bpy import context`).

Code that Blender runs later sees the real context: a function the add-on defines and calls from an
operator, a timer or a handler that `register()` adds, a module imported later, and `unregister()`.

## Why is this bad?

Blender imports an add-on and calls its `register()` with both replaced by stand-ins: `bpy.context`
has only `window_manager` and `preferences`, and `bpy.data` has nothing. Reading anything else
raises `AttributeError`, and the add-on fails to enable. A name bound to a stand-in keeps it after
`register()` returned, so every later read through that name raises.

## Examples

`my_addon/__init__.py`:

```py
import bpy

bl_info = {"name": "My add-on", "blender": (4, 2, 0)}

START = bpy.context.scene.frame_start  # error: [blender-restricted-context]
SCALE = bpy.context.preferences.view.ui_scale


def register():
    print(len(bpy.data.objects))  # error: [blender-restricted-context]


def unregister():
    print(bpy.context.scene, bpy.data.objects)
```

The example uses these minimal Blender stubs:

```toml
[environment]
python = "/.venv"
```

`/.venv/<path-to-site-packages>/bpy/__init__.pyi`:

```pyi
from . import types as types

context: types.Context
data: types.BlendData
```

`/.venv/<path-to-site-packages>/bpy/types.pyi`:

```pyi
class bpy_struct: ...
class ID(bpy_struct): ...
class Object(ID): ...

class Scene(ID):
    frame_start: int

class PreferencesView(bpy_struct):
    ui_scale: float

class Preferences(bpy_struct):
    view: PreferencesView

class BlendData(bpy_struct):
    objects: list[Object]

class Context(bpy_struct):
    scene: Scene
    preferences: Preferences
```
