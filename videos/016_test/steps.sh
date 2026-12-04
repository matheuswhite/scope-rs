# Test suites: `!test modem` runs the plugin's test_* functions against a fake
# modem while the panel in the corner fills with one dot per test. Jumping to
# the top freezes the view on the first exchanges; the end shows the summary.
fake_modem
send_line "!test modem"
wait_for '\[6/96\]' 20
press M-PPage 0.2
wait_for '96/96 modem' 60
sleep 1.5
press M-NPage 3.5
kill "$(cat "$WORK/modem.pid")" 2>/dev/null || true
press Escape
