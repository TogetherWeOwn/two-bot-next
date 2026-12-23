/** Orders for the rounds. Over all of them each player takes each turn, and follows each other player, equally often. */
export function orders(players) {
  const n = players.length;
  const first = players.map((_, i) => i % 2 ? (i + 1) / 2 : (n - i / 2) % n);
  const rows = players.map((_, shift) => first.map((i) => players[(i + shift) % n]));
  return n % 2 ? [...rows, ...rows.map((row) => row.toReversed())] : rows;
}
