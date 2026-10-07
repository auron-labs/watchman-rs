#!/bin/bash
OUTPUT_FOLDER="test-run"
OUTPUT_PATH_LOCAL="$HOME/Code/watchman-rs/$OUTPUT_FOLDER"
OUTPUT_PATH_REMOTE="/home/aaron/Code/watchman-rs/$OUTPUT_FOLDER"
rmz "$OUTPUT_PATH_LOCAL" || true
python3 scripts/run-downstream-boat.py --output "$OUTPUT_PATH_LOCAL"
rsync -avx --delete "$OUTPUT_PATH_LOCAL/" "covenent:$OUTPUT_PATH_REMOTE/"
