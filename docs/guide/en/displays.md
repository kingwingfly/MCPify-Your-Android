# Viewer, bubbles and takeover

The phone runs the virtual display. You can use MCP alone, watch a bubble on the phone, open a Linux viewer or watch both. App accounts, files and data remain shared.

## Check what your phone supports

Keep the phone unlocked and [try Calculator](start.md). Look for the task in Manager → Remote → Displays before checking your preferred way to watch it.

| Symptom | Next step |
| --- | --- |
| Active display but no bubble | Enable bubbles in Manager and check Android notifications and [bubble settings](https://developer.android.com/develop/ui/views/notifications/bubbles) for Prism Display. If bubbles are unavailable, use MCP alone or the Linux viewer |
| No picture-in-picture | Watch in an expanded bubble or the Linux viewer |
| One app has a blank screen or ignores typing | Compare with Calculator. Handle protected windows on the phone. If there is no verifiable editor, use main-screen assistance below |
| Tasks pause on lock | Unlock. Lock-screen operation needs an independent display group. It defaults to off each time the service starts |
| Even Calculator cannot start | Check the identity’s app permissions and service status. The viewer requires a working virtual display too. You can try [notification summaries](inbox.md) independently |

Once a bubble settles at a new size, the service adjusts the app layout. Observe the updated screen before tapping. Multi-window, keyboard and background behavior vary by device. Include the Android version, orientation and viewing method in any report.

## Close the right thing

| Action | Result |
| --- | --- |
| Close the Gateway panel | The service and open viewers keep running |
| Click × in the viewer | Only the desktop window closes. The phone display and bubble stay |
| Collapse a bubble or close picture-in-picture | The virtual display stays active and the agent can continue |
| Drag the bubble to × or explicitly destroy a display | That display ends, along with its bubble and stream |
| Open the same app on the phone and Android moves the task back | The old display ends. Remote clients cannot follow it to the main screen. Leave the app before explicitly reopening |

## Watch and control

Grant desktop viewing in Manager, then select the route and open the viewer. Auto-open can launch a window when a graphical session is available. Headless SSH still works. If the window is waiting for a display, launch an allowed app first.

The viewer starts in View. Control requires a separate phone decision. Mouse clicks and drags require both Tap and Swipe to allow Per session or Automatic. Move the window with the grip. The pin opens the system window menu. Floating windows fit the video. Maximized windows may have bars. Rotating a bubble can reflow the app.

To start picture-in-picture, double-tap the top of the expanded bubble and tap the leftmost toolbar icon. Moving or resizing the small window keeps the virtual display at its original resolution. The entire frame stays centered. You may see margins if the window and app have different shapes.

## Manual control or private takeover

Using the bubble or viewer pauses new agent inputs for about five seconds. Double-tap the top of the bubble and use the lock for longer manual control. Authorized clients can still observe.

For privacy, choose **Private** when asked for help. This suspends MCP observation, input and streaming. Choose Keep casting only if you want to share the screen and the six digits match on the phone and the existing viewer. That connection can only watch. Hand back through the notification or Manager. The agent must observe the display again.

If an app offers no verifiable text field, request main-screen typing assistance. Take over, open the app yourself, finish on the phone and return to the home screen. Hand back and explicitly reopen the app. Check the current page before continuing.
