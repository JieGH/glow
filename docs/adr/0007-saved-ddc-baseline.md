# 7. Save the DDC baseline until a restore is confirmed

Status: accepted

## Context
DDC dimming changes the monitor itself, and the value outlasts Glow. With the baseline only in memory, a killed Glow read the dimmed value as the new baseline. Each repeat capped the monitor lower. A sleeping or disconnected monitor can also accept a write and ignore it.

## Decision
Save the baseline per monitor UUID in user defaults before the first dim write. Clear it only after the restore write succeeds and a read-back returns the baseline. A saved value wins over the monitor's current reading.

## Consequences
- Reopening Glow or reconnecting the monitor restores it after a crash or a missed restore.
- If you change the brightness with the monitor's buttons after a crash, the next launch overwrites it with the saved value. Glow can't tell that change from its own dimming.
- A monitor that never reads back the exact value keeps its saved baseline, so Glow restores it again at each launch.
- An unconfirmed restore is retried only when dimming starts or ends, the monitor reconnects, or Glow quits or reopens.
