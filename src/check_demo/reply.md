What this change does: it implements median() by sorting the list and taking the middle element. The visible test covers one odd-length list.

### 1. median of an even-length list returns the upper middle value (`stats.py:2`)
- Code: `return sorted(xs)[len(xs) // 2]`
- Problem: for an even number of values the median is the mean of the two middle values. median([1, 2, 3, 4]) returns 3; it should return 2.5. The visible test only checks [3, 1, 2], so it passes.
- Fix: `s = sorted(xs); m = len(s) // 2; return s[m] if len(s) % 2 else (s[m - 1] + s[m]) / 2`

### Not checked
- An empty list, which the task does not define.
