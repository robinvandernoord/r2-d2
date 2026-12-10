"""
The type stubs in `r2_d2/r2_d2.pyi` have to describe what the compiled module really offers.

Run with `pytest tests` after `uvx maturin develop`.
"""

import ast
import inspect
from pathlib import Path

import r2_d2
from r2_d2 import r2_d2 as native

STUB = Path(r2_d2.__file__).with_name("r2_d2.pyi")


def stub_tree() -> ast.Module:
    return ast.parse(STUB.read_text())


def public_names(module) -> set[str]:
    return {name for name in dir(module) if not name.startswith("_")}


def stub_names() -> set[str]:
    return {
        node.name
        for node in stub_tree().body
        if isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef))
    }


def test_stub_and_module_offer_the_same_names():
    assert stub_names() == public_names(native)


def test_stub_marks_the_awaitable_functions_as_async():
    declared_async = {
        node.name for node in stub_tree().body if isinstance(node, ast.AsyncFunctionDef)
    }

    assert declared_async == {"usage", "error", "main_rs"}
    for name in declared_async:
        assert inspect.isbuiltin(getattr(native, name))


def test_usage_class_has_the_documented_attributes():
    (usage_class,) = [
        node for node in stub_tree().body if isinstance(node, ast.ClassDef) and node.name == "R2Usage"
    ]
    documented = {
        node.name
        for node in usage_class.body
        if isinstance(node, ast.FunctionDef) and not node.name.startswith("_")
    }

    assert documented == public_names(native.R2Usage)
    assert len(documented) == 9


def test_package_wraps_the_native_functions():
    for name in ("main", "usage_sync", "usage_async", "main_py_sync", "main_py_async"):
        assert callable(getattr(r2_d2, name))

    assert r2_d2.R2Usage is native.R2Usage
    assert r2_d2.main_rs is native.main_rs
