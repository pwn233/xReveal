#!/usr/bin/python3 -I
"""The macOS card's runner, by its old name (#222): runs card.py, one runner for both OSes.

    /usr/bin/python3 -I scripts/verify/card-macos.py [--quick] [--no-manual] [--out DIR] ...

Everything (options, steps, rules, the run folder) is card.py's; see scripts/verify/README.md.
"""
import os
import runpy
import sys

sys.argv[0] = os.path.join(os.path.dirname(os.path.abspath(__file__)), "card.py")
runpy.run_path(sys.argv[0], run_name="__main__")
