"""The conditions of a scene file: short Python expressions over the state.

    pointer.owner == "discover-bar" and not selection.dragging
    distance(camera.at, start.camera.at) > 1

Only what `_ALLOWED` lists can be written: names, numbers, comparisons,
arithmetic and the functions handed in, so a scene file cannot run code.
"""

from __future__ import annotations

import ast
import operator
from collections.abc import Mapping

_ARITHMETIC = {ast.Add: operator.add, ast.Sub: operator.sub, ast.Mult: operator.mul, ast.Div: operator.truediv}
_COMPARISONS = {
    ast.Eq: operator.eq, ast.NotEq: operator.ne, ast.Lt: operator.lt, ast.LtE: operator.le,
    ast.Gt: operator.gt, ast.GtE: operator.ge, ast.Is: operator.is_, ast.IsNot: operator.is_not,
    ast.In: lambda left, right: left in right, ast.NotIn: lambda left, right: left not in right,
}  # fmt: skip
_ALLOWED = (
    ast.Expression, ast.BoolOp, ast.And, ast.Or, ast.UnaryOp, ast.Not, ast.USub, ast.BinOp, ast.operator,
    ast.Compare, ast.cmpop, ast.Call, ast.Name, ast.Load, ast.Attribute, ast.Subscript, ast.Constant,
    ast.List, ast.Tuple,
)  # fmt: skip


class BadCondition(ValueError):
    """A condition that cannot be read, or asks for something that is not there."""


class Missing(BadCondition):
    """A condition about something that is not there now, though it may come."""


def parse(text: str) -> ast.expr:
    """Reads a condition, refusing anything but a plain expression."""
    try:
        tree = ast.parse(text, mode="eval")
    except SyntaxError as error:
        raise BadCondition(f"{text!r}: {error.msg}") from error
    for node in ast.walk(tree):
        plain_call = not isinstance(node, ast.Call) or (isinstance(node.func, ast.Name) and not node.keywords)
        if not isinstance(node, _ALLOWED) or not plain_call:
            raise BadCondition(f"{text!r}: {type(node).__name__} is not allowed in a condition")
    return tree.body


def evaluate(text: str, names: Mapping[str, object]) -> object:
    """The value of a condition, with state sections and functions in `names`."""

    def value(node: ast.expr) -> object:
        match node:
            case ast.Constant():
                return node.value
            case ast.List() | ast.Tuple():
                return [value(item) for item in node.elts]
            case ast.Name():
                if node.id not in names:
                    raise BadCondition(f"{text!r}: there is no {node.id!r}; there are {', '.join(sorted(names))}")
                return names[node.id]
            case ast.Attribute():
                owner = value(node.value)
                if owner is None:
                    return None
                if owner == {}:
                    raise Missing(f"{text!r}: {ast.unparse(node.value)} is empty")
                if not isinstance(owner, Mapping) or node.attr not in owner:
                    there = ", ".join(sorted(owner)) if isinstance(owner, Mapping) else repr(owner)
                    raise BadCondition(f"{text!r}: no {node.attr!r} among {there}")
                return owner[node.attr]
            case ast.Subscript():
                owner, key = value(node.value), value(node.slice)
                try:
                    return owner[key]
                except LookupError:
                    raise Missing(f"{text!r}: {ast.unparse(node.value)} has no {key!r}") from None
            case ast.BoolOp(op=ast.And()):
                return all(value(part) for part in node.values)
            case ast.BoolOp():
                return any(value(part) for part in node.values)
            case ast.UnaryOp(op=ast.Not()):
                return not value(node.operand)
            case ast.UnaryOp():
                return -value(node.operand)
            case ast.BinOp():
                return _ARITHMETIC[type(node.op)](value(node.left), value(node.right))
            case ast.Compare():
                left = value(node.left)
                for operation, right in zip(node.ops, map(value, node.comparators), strict=True):
                    if not _COMPARISONS[type(operation)](left, right):
                        return False
                    left = right
                return True
            case ast.Call():
                function = value(node.func)
                if not callable(function):
                    raise BadCondition(f"{text!r}: {ast.unparse(node.func)} is not a function")
                return function(*map(value, node.args))
        raise BadCondition(f"{text!r}: {ast.unparse(node)} is not allowed")

    try:
        return value(parse(text))
    except TypeError as error:
        raise BadCondition(f"{text!r}: {error}") from error
