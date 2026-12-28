// Short numbers: nine digits, the first is 1 to 9, the last is a Damm check
// digit. That leaves 90 million numbers.

const DAMM = [
  "0317598642",
  "7092154863",
  "4206871359",
  "1750983426",
  "6123045978",
  "3674209581",
  "5869720134",
  "8945362017",
  "9438617205",
  "2581436790",
];

const FIRST = 10_000_000;
export const COUNT = 90_000_000;

function damm(digits) {
  let interim = 0;
  for (const digit of digits) interim = Number(DAMM[interim][Number(digit)]);
  return interim;
}

export function validNumber(text) {
  return /^[1-9][0-9]{8}$/.test(text) && damm(text) === 0;
}

/** The number at `index`, from 0 to COUNT - 1. */
export function numberAt(index) {
  const digits = String(FIRST + index);
  return digits + damm(digits);
}

/** An unbiased random number. */
export function randomNumber() {
  const limit = Math.floor(2 ** 32 / COUNT) * COUNT;
  const word = new Uint32Array(1);
  do crypto.getRandomValues(word);
  while (word[0] >= limit);
  return numberAt(word[0] % COUNT);
}
