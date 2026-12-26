# Connection prototype

A clickable mock-up of section 2 of the plan, for watching people use it. Open `index.html` in any
browser; it needs no server and no build. Pick what each side is (TV, phone, browser or app) and
which side already has data.

Everything is simulated on one page: there is no relay, no encryption and no real code entry limit.
The QR is a drawing, not a scannable code. Use it to test wording, order and focus, not security.

- The TV side works with arrow keys, OK (Enter), Back (Escape) and number keys only.
- `?lang=hu` starts in Hungarian.
- `?fast` skips the artificial delays.
- The strip at the bottom records time to connect, key presses on the TV and wrong codes. Copy it
  into the session notes.

## Running a session

The exit criterion for 0.0 is five people connecting without help. For each person:

1. Set the two devices to the pair under test, and hand over without explaining what sync is.
2. Say only: "You saved films on this one. Make them appear on that one."
3. Do not help. Note where they hesitate, what they say, and the measurements in the strip.

| # | Pair | Connected without help | Seconds | Wrong codes | Where they hesitated |
|---|---|---|---|---|---|
| 1 | TV + phone | | | | |
| 2 | TV + browser | | | | |
| 3 | browser + phone | | | | |
| 4 | TV + TV | | | | |
| 5 | phone + app | | | | |
