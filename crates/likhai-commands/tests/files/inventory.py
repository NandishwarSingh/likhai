#!/usr/bin/env python3
# -*- coding: utf-8 -*-
# explain this: the stock file is written by the till, so it can be half there.
"""Counts what is left in the shop.

# fix: not a comment, a line of the docstring
"""

#explain why this is imported late
#fix later
#model
from __future__ import annotations

import csv
import sys  # model names are read from the arguments
from dataclasses import dataclass, field

#: The model every price list starts from.
DEFAULT_MODEL = "standard"
#explain
#fix
#model = "deluxe"
#fix: the old name was kept for the reports
#FIX the old name was kept for the reports
#fixme handle an empty list
#modeling is done elsewhere
COLOURS = ["#fff", "#f1f1f1", "#e0e0e0"]  # fix the last one


# region model
@dataclass
class Item:
    name: str
    count: int = 0  #fix this default
    model: str = DEFAULT_MODEL  #model
    tags: list[str] = field(default_factory=list)

    #e.g. "2 x tea"
    def label(self) -> str:
        #explain the format
        #  explain more
        ## fix the plural
        ##fix the plural
        ###
        return f"{self.count} x {self.name}"  # explain

    # !fix
    #! fix
    #!fix
    def is_empty(self) -> bool:
        return self.count == 0
# endregion


def read(path: str) -> list[Item]:
    #f = open(path)
    #m = {}
    #ex = None
    items = []
    with open(path, newline="") as file:
        for row in csv.reader(file):
            if not row or row[0].startswith("#"):
                continue  #explain: comments are allowed in the file
            #fix(anna): the count may be missing
            #fix-me too
            #explain/fix
            items.append(Item(row[0], int(row[1])))
    return items


def total(items: list[Item]) -> int:
    #fix make this handle an empty list
    #	explain with a tab
	#model with a tab before it
    return sum(item.count for item in items)


QUERY = """
    SELECT name  # fix
    #model
"""

if __name__ == "__main__":
    # type: ignore
    #pylint: disable=invalid-name
    print(total(read(sys.argv[1])))  # noqa: T201
    #
    #
