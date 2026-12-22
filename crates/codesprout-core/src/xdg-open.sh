#!/bin/sh
# Written by CodeSprout: opens the sign-in page in the browser chosen in the app.
browser=$CODESPROUT_BROWSER
profile=$CODESPROUT_BROWSER_PROFILE
# the browser may start other programs: they need the real xdg-open
PATH=$CODESPROUT_PATH
export PATH
unset CODESPROUT_BROWSER CODESPROUT_BROWSER_PROFILE CODESPROUT_PATH
if [ -n "$profile" ]; then
    set -- "--profile-directory=$profile" "$@"
fi
set -- "$browser" "$@"
# in a session of its own, so cancelling the sign-in does not close the browser
if command -v setsid >/dev/null 2>&1; then
    set -- setsid "$@"
fi
exec "$@" </dev/null >/dev/null 2>&1
