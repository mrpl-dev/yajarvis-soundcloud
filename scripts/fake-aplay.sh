#!/bin/sh
# Stands in for aplay in the PC test (scripts/protocol_test.py): says it started and swallows the PCM.
echo "fake-aplay: start $*" >&2
exec cat > /dev/null
