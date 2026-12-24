#!/usr/bin/env bash
set -eu
mkdir -p out
adb shell wm size 1344x2992; adb shell wm density 480
adb shell settings put global hide_error_dialogs 1
for cut in none tall; do
  [ $cut = none ] || { adb shell cmd overlay enable --user 0 com.android.internal.display.cutout.emulation.tall || true; sleep 3; }
  for start in upright sideways; do
    for v in before after; do
      adb uninstall t.rot >/dev/null 2>&1 || true
      adb install -r $v.apk >/dev/null
      adb shell settings put system accelerometer_rotation 0
      if [ $start = upright ]; then adb shell settings put system user_rotation 0; else adb shell settings put system user_rotation 1; fi
      sleep 2; adb logcat -c
      adb shell am start -W -n t.rot/.Main >/dev/null; sleep 9
      echo "RESULT cutout=$cut start=$start $v"
      adb logcat -d -s hestia:I AndroidRuntime:E | grep -v beginning | sed 's/^.*hestia *: /   /'
      adb exec-out screencap -p > out/$cut-$start-$v.png
      adb shell am force-stop t.rot
    done
  done
done 2>&1 | tee out/results.txt
