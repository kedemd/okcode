"""Sample source for tests/robustness.rs: every construct the Python walk reads.

Multibyte characters for cuts inside a character: Größe, naïve, 日本語, 😀.
"""
import os
import os.path as osp
from collections import OrderedDict, defaultdict as dd
from . import sibling
from ..pkg.mod import *
from typing import (
    Any,
    Optional as Opt,
)

LIMIT = 10
NAME: str = "größe"
handlers = {}


class Base(object):
    """A base class."""

    size = LIMIT

    def __init__(self, name: str = "naïve") -> None:
        "Docstring as a plain string."
        self.name = name
        self.items = OrderedDict()
        super().__init__()

    @property
    def count(self) -> int:
        return len(self.items)


class Registry(Base, abc.ABC, metaclass=Meta):
    # a comment before the docstring
    """Holds items."""

    def add(self, key, value=None, *args, **kwargs):
        item = Item(key)
        other = factory.make(key)
        self.items[key] = item
        self.log("added %s" % key)
        os.path.join("a", "b")
        return item

    async def fetch(self, url):
        async with session.get(url) as r:
            data = await r.json()
        return [x for x in data if x]

    def _private(self):
        def inner(a, b):
            return a + b
        lam = lambda x: x * 2
        try:
            value = inner(1, 2)
        except (ValueError, KeyError) as e:
            raise RuntimeError("bad 😀") from e
        finally:
            pass
        while True:
            break
        for i, (a, b) in enumerate(zip([1], [2])):
            print(i, a, b, sep="—")
        return lam(value)


def top_level(x: int) -> int:
    """Top-level function."""
    if x > 0:
        return top_level(x - 1)
    elif x < 0:
        return -1
    else:
        return 0


@decorator(arg=1)
def decorated():
    global LIMIT
    LIMIT = 2
    match LIMIT:
        case 1 | 2:
            pass
        case {"k": v}:
            pass
        case _:
            pass


registry = Registry("r")
registry.add("k")
result = top_level(3)
print(f"result={result!r:>10} {NAME}")
