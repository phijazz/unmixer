#!/bin/sh
# Remove UnMixer, its virtual audio driver and (optionally) its settings.
HAL=/Library/Audio/Plug-Ins/HAL
rm -rf /Applications/UnMixer.app "$HOME/Applications/UnMixer.app"
echo "Removed the application."
if [ -L /usr/local/bin/unmixer ]; then
    rm -f /usr/local/bin/unmixer 2>/dev/null || sudo rm -f /usr/local/bin/unmixer
fi
# Leftovers from the time the application was called MacMixer.
rm -rf "$HOME/Applications/MacMixer.app" /Applications/MacMixer.app 2>/dev/null || true
if [ -d "$HAL/MacMixer.driver" ] || [ -d /Applications/MacMixer.app ]; then
    echo "Removing the former MacMixer version (administrator password required)."
    sudo sh -c "rm -rf '$HAL/MacMixer.driver' /Applications/MacMixer.app && killall coreaudiod"
fi
if [ -d "$HAL/UnMixer.driver" ]; then
    echo "Removing the virtual audio driver (administrator password required)."
    sudo sh -c "rm -rf '$HAL/UnMixer.driver' && killall coreaudiod" && echo "Removed the driver."
fi
printf "Also delete the saved mixer setup? [y/N] "
read -r answer
case "$answer" in
    y|Y|yes|o|O|oui) rm -rf "$HOME/Library/Application Support/UnMixer"; echo "Removed the settings." ;;
esac
