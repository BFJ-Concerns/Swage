#!/bin/sh
if [ "$1" = "--sandbox-exec" ]; then
    shift
    SWAGE_TEST_GOVERNED_PROGRAM="$*"
    export SWAGE_TEST_GOVERNED_PROGRAM
fi
exec "${0%/*}/dispatcher-test" --exact turn::dispatcher::tests::degraded_python_records_http_without_bubblewrap --nocapture
