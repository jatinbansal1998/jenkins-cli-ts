import { describe, expect, test } from "bun:test";
import { parseKeyringEnvironment } from "../scripts/run-with-linux-keyring";

describe("Linux keyring runner", () => {
  test("parses only supported environment assignments from the daemon", () => {
    expect(
      parseKeyringEnvironment(`
GNOME_KEYRING_CONTROL=/run/user/1000/keyring
SSH_AUTH_SOCK='/run/user/1000/keyring/ssh'; export SSH_AUTH_SOCK;
UNRELATED=value
malformed output
`),
    ).toEqual({
      GNOME_KEYRING_CONTROL: "/run/user/1000/keyring",
      SSH_AUTH_SOCK: "/run/user/1000/keyring/ssh",
    });
  });
});
