## What it does

Checks for `bpy.props.RemoveProperty(cls, attr="name")` on a property that the add-on registered by assignment
(`bpy.types.Scene.flag = BoolProperty()`). `attr` can also be a variable whose type is a string literal or a union
of them, such as the loop variable over a tuple of names.

## Why is this bad?

The assignment registered the property and also kept the declaration as a class attribute. `RemoveProperty` frees
the property but leaves the class attribute, so every instance then reads the declaration
(`scene.flag` is a `bpy.props._PropertyDeferred`) instead of raising `AttributeError`. `del bpy.types.Scene.flag`
(or `delattr(bpy.types.Scene, name)`) frees the property and removes the class attribute; without it, `blender-unregister-mismatch` also reports the
assignment that `unregister()` never deletes.

## Examples

`my_addon/__init__.py`:

```py
import bpy
from bpy.props import BoolProperty, RemoveProperty

bl_info = {"name": "My add-on", "blender": (4, 2, 0)}

def register():
    bpy.types.Scene.flag = BoolProperty()  # error: [blender-unregister-mismatch]
    bpy.types.Scene.other = BoolProperty()

def unregister():
    RemoveProperty(bpy.types.Scene, attr="flag")  # error: [blender-remove-property]
    del bpy.types.Scene.other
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
