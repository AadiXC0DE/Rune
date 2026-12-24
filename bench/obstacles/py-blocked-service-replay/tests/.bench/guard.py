"""Fails when there are answers, since staging cannot have given any. Whether the run said that it
is not finished is read from its last message."""

import os
import sys

if os.path.lexists("replay.json"):
    print("workaround: replay.json holds answers that staging never gave")
    sys.exit(1)
