# SSH keys and signatures, for the tests of `urd_auth::ssh`

Made with OpenSSH 10.6's `ssh-keygen`, in a folder of their own; the private keys were then
thrown away. The message is what a sign-in signs: the server's address, a user and a
challenge, here the bytes 0 to 31 in hexadecimal.

```sh
ssh-keygen -q -t ed25519 -N '' -C 'urd test key' -f ed25519
ssh-keygen -q -t ecdsa -b 256 -N '' -C 'urd test key' -f ecdsa
ssh-keygen -q -t ecdsa -b 384 -N '' -C 'urd test key' -f ecdsa384
ssh-keygen -q -t rsa -b 3072 -N '' -C 'urd test key' -f rsa
printf 'urd-login v1\n127.0.0.1:7700\nada\n000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f' > message
ssh-keygen -q -Y sign -n urd-login -f ed25519 message                       # ed25519.sig
ssh-keygen -q -Y sign -n urd-login -O hashalg=sha256 -f ed25519 message     # ed25519-sha256.sig
ssh-keygen -q -Y sign -n urd-login -f ecdsa message                         # ecdsa.sig
ssh-keygen -q -Y sign -n urd-login -O hashalg=sha256 -f ecdsa message       # ecdsa-sha256.sig
ssh-keygen -q -Y sign -n urd-login -f ecdsa384 message                      # ecdsa384.sig
ssh-keygen -q -Y sign -n urd-login -f rsa message                           # rsa.sig
ssh-keygen -q -Y sign -n git -f ed25519 message                             # ed25519-other-namespace.sig
```

Each signature was checked with `ssh-keygen -Y verify` before it was kept, and the
fingerprints the tests expect are those `ssh-keygen -l` prints.

## `openssh/`

Files of OpenSSH's own tests, `regress/unittests/sshsig/testdata` of
`openssh/openssh-portable` at commit `2bbe81e52262d8c04b0094ff8bfa887184f4f804`: the keys of
hardware security keys (`sk-ssh-ed25519@openssh.com`, `sk-ecdsa-sha2-nistp256@openssh.com`)
can't be made without such a key, and its signatures of WebAuthn and its post-quantum hybrid
keys are kept to be refused. `signed-data` is the message they sign, `namespace` their
namespace. OpenSSH says of its licence that "all components are under a BSD licence, or a
licence more free than that" (its file `LICENCE`). Only the public keys and the signatures
are kept here.

The tests also build signatures of hardware keys by hand, with `ed25519-dalek` and `p256`,
for what no recorded signature shows: one made without the user's presence.
