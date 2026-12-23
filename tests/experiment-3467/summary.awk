# results/growth.tsv and results/steady.tsv in a few lines. growth.sh measures 40,000 dispatches, steady.sh 2,000 a day.
BEGIN { FS = "\t" }
FILENAME ~ /growth/ { sum[$1, $2] += $5 + $6; seeds[$1]; if ($3 == "packed_history") blocks[$1, $2] += $5 + $6 }
FILENAME ~ /steady/ { for (i = 2; i <= 4; i++) size[$1, i] = $i }
function growth(layout, base, what,   s) {
  for (s in seeds) printf "%-46s seed %s  %8.2f -> %6.2f bytes per dispatch  %6.1f times slower  (blocks %5.2f)\n", what, s,
    sum[s, base] / 40000, sum[s, layout] / 40000, sum[s, base] / sum[s, layout], blocks[s, layout] / 40000
}
function slope(i) { return (size[24, i] - size[8, i]) / (16 * 2000) }
END {
  growth("packed", "today", "same batch, nothing expired yet")
  growth("ceiling", "today", "  ceiling: also rows live SQL must read")
  growth("packed-v12", "today-v12", "after retention, policy v12")
  growth("packed-old", "today-old", "after retention, older policy")
  printf "%-46s seed 1  %8.2f -> %6.2f bytes per dispatch  %6.1f times slower\n", "plain VACUUM, day 8 to 24", slope(2), slope(3), slope(2) / slope(3)
  printf "%-46s seed 1  %8.2f -> %6.2f bytes per dispatch  %6.1f times slower\n", "  and two tables reindexed every 8th night", slope(2), slope(4), slope(2) / slope(4)
}
