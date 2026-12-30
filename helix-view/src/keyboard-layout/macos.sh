case "$1" in
    get)
        exec macism
        ;;
    set)
        exec macism "$2" 0
        ;;
    normal)
        inputs=$(/usr/bin/defaults read com.apple.HIToolbox AppleEnabledInputSources 2>/dev/null)
        if printf '%s\n' "$inputs" | /usr/bin/grep -q '"KeyboardLayout Name" = ABC'; then
            printf '%s\n' 'com.apple.keylayout.ABC'
        elif printf '%s\n' "$inputs" | /usr/bin/grep -q '"KeyboardLayout Name" = US'; then
            printf '%s\n' 'com.apple.keylayout.US'
        else
            printf '%s\n' 'com.apple.keylayout.ABC'
        fi
        ;;
esac
