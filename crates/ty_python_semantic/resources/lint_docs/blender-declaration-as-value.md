## What it does

Checks for a Registered property read on the class object (`bpy.types.Scene.flag`) in a truth test, a comparison
or formatting (an f-string, `str()`, `repr()`, `print()`, `%` or `.format()` on a `str`, the arguments after the
message of a `logging` call), where the property's value was meant.

## Why is this bad?

Registering `bpy.types.Scene.flag = BoolProperty()` also keeps the declaration as a class attribute, so a read on
the class gives the declaration, a `bpy.props._PropertyDeferred`, and never a scene's value. A truth test on it is
always true (`if bpy.types.Scene.flag:` runs whatever the value), a comparison is always false
(`bpy.types.Scene.flag == False`), and formatting shows the declaration. The value is on each instance:
`context.scene.flag`.

While this rule is enabled, `redundant-condition` does not also report such a truth test.

Reading the declaration on purpose stays accepted: its `keywords` and `function`, `isinstance`, `hasattr` and
`del`.

## Examples

`my_addon/__init__.py`:

```py
import bpy
from bpy.props import BoolProperty

bl_info = {"name": "My add-on", "blender": (4, 2, 0)}

def report(scene: bpy.types.Scene) -> None:
    if bpy.types.Scene.flag:  # error: [blender-declaration-as-value]
        print("always printed")
    if scene.flag:  # the scene's value
        print("printed when the flag is set")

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
