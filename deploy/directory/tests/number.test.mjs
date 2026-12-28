import assert from "node:assert/strict";
import { test } from "node:test";
import { COUNT, numberAt, randomNumber, validNumber } from "../src/number.js";
import { network } from "../src/address.js";

test("a number has nine digits, does not start with 0 and ends in a check digit", () => {
  assert.equal(COUNT, 90_000_000);
  assert.equal(numberAt(0), "100000006");
  assert.equal(numberAt(COUNT - 1), "999999999");
  for (let i = 0; i < 10_000; i++) {
    const number = randomNumber();
    assert.match(number, /^[1-9][0-9]{8}$/);
    assert.ok(validNumber(number));
  }
});

test("every wrong digit and every swap of neighbors is noticed", () => {
  for (let i = 0; i < 2_000; i++) {
    const number = numberAt(Math.floor((i * COUNT) / 2_000) + (i % 97));
    for (let at = 0; at < 9; at++) {
      const [before, digit, after] = [number.slice(0, at), number[at], number.slice(at + 1)];
      for (const other of "0123456789") {
        if (other !== digit) assert.ok(!validNumber(before + other + after));
      }
      if (after && after[0] !== digit) {
        assert.ok(!validNumber(before + after[0] + digit + after.slice(1)));
      }
    }
  }
});

test("limits count IPv4 addresses alone and IPv6 addresses by /64", () => {
  assert.equal(network("192.0.2.7"), "192.0.2.7");
  assert.equal(network("::ffff:192.0.2.7"), "192.0.2.7");
  assert.equal(network("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2");
  assert.equal(network("2001:0DB8:0001:0002::1"), "2001:db8:1:2");
  assert.equal(network("2001:db8::1"), "2001:db8:0:0");
  assert.equal(network("2001:db8:0:0:ffff::"), "2001:db8:0:0");
  assert.equal(network("::1"), "0:0:0:0");
  assert.equal(network(""), "");
});
