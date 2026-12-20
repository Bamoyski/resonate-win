# Quick start (Windows)

1. **Download `Resonate.exe`** from the
   [latest release](https://github.com/Bamoyski/resonate-win/releases/latest).
2. **Double-click it.** There is no installer, no command line and no separate service to start.
3. **Pair your headphone once** in Windows: *Settings › Bluetooth & devices › Add device ›
   Bluetooth*, then pick your headphone.
4. **Close the B&W Music app** on your phone (and disconnect the headphone there if it is
   connected) — only one app can hold the control connection.
5. Press **Connect headphone** in the app.

That's it. Use the buttons in the window; every change is confirmed by the headphone before the
screen updates.

## Wired listening

USB-C and 3.5 mm audio work without Bluetooth. Plug in the cable and the audio path appears in the
app. Bluetooth *control* (ANC, tone, wear sensor…) needs the headphone's Bluetooth LE connection;
on 3.5 mm the headphone is off and cannot be controlled.

## If something doesn't work

| What you see | What to do |
| --- | --- |
| "Access denied" while connecting | Free the headphone: Bluetooth off on your phone, close the B&W app. Then remove it in *Windows Settings › Bluetooth & devices* and pair it again. |
| Nothing found when scanning | Wake the headphone, keep it close, and make sure Bluetooth is on in Windows. |
| No Bluetooth at all | You can still use wired audio; control is not possible without Bluetooth LE. |
| Window does not open (VM / no GPU driver) | The app needs OpenGL 3.3+ from your graphics driver. Virtual machines without GPU acceleration may not provide it. Install the latest Windows updates, enable GPU acceleration for the VM, or run it on a machine with a real GPU driver. An error dialog explains the failure. |

Stuck? Open **Troubleshooting & help** inside the app and press **Copy diagnostics** before
reporting the problem at <https://github.com/Bamoyski/resonate-win/issues>.
