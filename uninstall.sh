#!/bin/sh
# Remove UnMixer from macOS: the application, the unmixer command, the virtual audio
# driver and (optionally) the saved setup. Also shipped inside the application:
#   unmixer --uninstall
# Everything is in a function so that the script is fully read before it removes the
# application it may be stored in.
main() {
    HAL=/Library/Audio/Plug-Ins/HAL
    if pgrep -xq unmixer; then
        echo "UnMixer is running: quit it first."
        exit 1
    fi
    # What the current user may remove without a password.
    rm -rf "$HOME/Applications/UnMixer.app" "$HOME/Applications/MacMixer.app"
    rm -rf /Applications/UnMixer.app /Applications/MacMixer.app 2>/dev/null
    [ -L /usr/local/bin/unmixer ] && rm -f /usr/local/bin/unmixer 2>/dev/null
    # The rest belongs to the administrator (MacMixer is the application's former name).
    if [ -e /Applications/UnMixer.app ] || [ -e /Applications/MacMixer.app ] || [ -L /usr/local/bin/unmixer ] \
        || [ -e "$HAL/UnMixer.driver" ] || [ -e "$HAL/MacMixer.driver" ]; then
        echo "Removing the application, the command and the audio driver"
        echo "(administrator password required; sound stops for a second or two)."
        had_driver=no
        { [ -e "$HAL/UnMixer.driver" ] || [ -e "$HAL/MacMixer.driver" ]; } && had_driver=yes
        sudo sh -c "rm -rf /Applications/UnMixer.app /Applications/MacMixer.app '$HAL/UnMixer.driver' '$HAL/MacMixer.driver'
            rm -f /usr/local/bin/unmixer
            pkgutil --forget org.unmixer.pkg >/dev/null 2>&1
            pkgutil --forget org.macmixer.pkg >/dev/null 2>&1
            [ $had_driver = yes ] && killall coreaudiod
            true" || { echo "Not removed."; exit 1; }
    fi
    echo "UnMixer is removed."
    printf "Also delete the saved mixer setup? [y/N] "
    read -r answer
    case "$answer" in
        y|Y|yes|o|O|oui)
            rm -rf "$HOME/Library/Application Support/UnMixer" "$HOME/Library/Application Support/MacMixer"
            echo "Removed the setup."
            ;;
    esac
}
main
