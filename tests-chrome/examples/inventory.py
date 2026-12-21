"""Validate the browser inventory and run selected scenarios."""
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "rtc" / "tests-chrome"))

from chrome_suite import main

if __name__ == "__main__":
    try:
        main(ROOT)
    except (OSError, ValueError) as error:
        sys.exit(str(error))
