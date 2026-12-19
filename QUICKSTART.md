# Quick start (Windows)

1. **Download** `resonate.exe` and `resonate-gui.exe` from the
   [latest release](https://github.com/Bamoyski/resonate-win/releases/latest) into **one folder**
   (for example `Desktop\Resonate`). They must sit side by side.
2. **Pair your headphone once** in Windows: *Settings → Bluetooth & devices → Add device →
   Bluetooth*, then pick your headphone.
3. **Close the B&W Music app** on your phone (and disconnect the headphone there if it is
   connected) — only one app can hold the control connection.
4. **Double-click `resonate-gui.exe`.** The window starts the background service itself and
   connects automatically.

That's it. Use the buttons in the window; every change is confirmed by the headphone before the
screen updates.

## Wired listening

USB-C and 3.5 mm audio work without Bluetooth. Plug in the cable and the audio path appears in the
app. Bluetooth *control* (ANC, tone, wear sensor…) needs the headphone's Bluetooth LE connection;
on 3.5 mm the headphone is off and cannot be controlled.

## If something doesn't work

| What you see | What to do |
| --- | --- |
| "Access denied" while connecting | Free the headphone: Bluetooth off on your phone, close the B&W app. Then remove it in *Windows Settings → Bluetooth & devices* and pair it again. |
| Nothing found when scanning | Wake the headphone, keep it close, and make sure Bluetooth is on in Windows. |
| No Bluetooth at all | You can still use wired audio; control is not possible without Bluetooth LE. |
| App says the background service could not start | Keep both `.exe` files in the same folder and reopen the app. |

Stuck? Open **Troubleshooting & help** inside the app and press **Copy diagnostics** before
reporting the problem at <https://github.com/Bamoyski/resonate-win/issues>.
