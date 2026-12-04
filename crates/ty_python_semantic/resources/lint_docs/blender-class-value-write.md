## What it does

Checks for a value written to a Blender property on the class object (`bpy.types.Scene.flag = True`) instead of on
an instance (`context.scene.flag = True`): a Registered property, or a built-in RNA property such as
`frame_end`.

## Why is this bad?

Blender accepts the write silently, and neither form sets a value:

- Over a Registered property, Blender frees the property and keeps the value as a plain class attribute. Every
  instance then reads that one shared value, nothing is saved with the file, and the property is gone from the UI.
- Over a built-in RNA property, the value becomes a class attribute that no instance reads: `scene.frame_end` keeps
  its own value.

Assigning a declaration (`bpy.types.Scene.flag = BoolProperty()`) registers the property and is not reported.

A value written over an Annotated property (`MyGroup.count = 5`, with `count: IntProperty()` in the class body) is
reported by `invalid-attribute-access` instead, with a note that Blender frees that property too.

## Examples

`my_addon/__init__.py`:

```py
import bpy
from bpy.props import BoolProperty

bl_info = {"name": "My add-on", "blender": (4, 2, 0)}

def reset(scene: bpy.types.Scene) -> None:
    bpy.types.Scene.flag = True  # error: [blender-class-value-write]
    bpy.types.Scene.frame_end = 250  # error: [blender-class-value-write]
    scene.flag = True  # sets the scene's value

def register():
    bpy.types.Scene.flag = BoolProperty()

def unregister():
    del bpy.types.Scene.flag
```

The example uses these minimal Blender stubs:

```toml
[environment]
python = "/.venv"
```

`/.venv/<path-to-site-packages>/bpy/__init__.pyi`:

```pyi
from . import props as props, types as types
```

`/.venv/<path-to-site-packages>/bpy/props.pyi`:

```pyi
from typing import Any

class _PropertyDeferred: ...

def BoolProperty(**kwargs: Any) -> _PropertyDeferred: ...
def FloatProperty(**kwargs: Any) -> _PropertyDeferred: ...
def RemoveProperty(cls: type, /, *, attr: str) -> None: ...
```

`/.venv/<path-to-site-packages>/bpy/types.pyi`:

```pyi
class bpy_struct: ...
class ID(bpy_struct): ...
class Object(ID): ...
class Scene(ID):
    frame_end: int
```
