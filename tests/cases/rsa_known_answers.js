// RSA against values OpenSSL and node made: key parsing (PKCS#8, PKCS#1, SPKI),
// PKCS#1 v1.5 signatures, OAEP and PKCS#1 v1.5 decryption, and the raw
// private-encrypt / public-decrypt pair. The key exists only for this file.
const crypto = require('crypto');
const pkcs8 = `-----BEGIN PRIVATE KEY-----
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQCUHDAwFQXnQNy0
jbWVAshQmYh986o61FtoAh5N74MV+FgEDFlrPKFut70Gh11Pb5iZ+NXHRstBX0Jy
pEgQxwab4nzxO/RQztc697D2xSvS5wsMNwpVnEuXWKskJu6Rain+E7x+ZdyWVE1w
dx1HoaVwTUZnT/qdeoBIPDBC3uA+NZNXn6ZS/XkaIsuSfgVx7OupqCDaWnMCWIQb
sDFWc9+POIqKU2J7fEx3t0L6G1xQkh9DrkcFr1iTMabMMjE2mRWto6rKSX7a+Wzf
U3Mk6qlAYZzB2z5JA6Iue4kHvE1OFfcGBkHTgKa6X6R47OuTREBCGub3lh4TKPSv
P5kJDC87AgMBAAECggEAAulm3BJeHV3dDLfuewMDffJX5xkKAzLgRdKu7wY1L2fv
KC1oWwDlo9nkoo8zCmRLa1FmkxTZwp+CKMsNGmeGfzx5F6BU/qwUOiOSBVI3uO+A
Aiw0pU5D5bJBfGcCTBeZGCvxNJiNiGk9WGd1jfj6ZiWVPdFU3p10ge3lj5CztASY
Ab5ZqDNCyMHdbcC6XTLmb62dNJau+QVFG1Sv8/DtBaXbvTtPORb27PWReOzHYtfa
qg9YVP/PBfLTSpM/1fmAhIioQww4/HZXBgFa7epZ2am5Pvl8f/7uH9l+Ad9YZ3za
dePurAC+KoymLfTxdIrC+zSm8F+mBbtcDTA2hcJI4QKBgQDIk8LnEvnlW1yW0hP7
BvoKYQatQyGYtjluqA9Y0mZU+4/6bpI2s3U6ZOeAA9w0e7nXQxpYH+HY7DGUawPz
axmsvqw19C6gjGNZM1UBSY+o83BJfbqGYPxPQ8tYQoh9QKt3Tp7H5LPlCfCafEP3
5gdXP1zTrjbbdUjrI2Edu3Af4QKBgQC9CQ9xj0MtSl7iqFdIiLgvns6gNHDHKvi0
n9wpVLdu4cnUOCiI4qrlhitrx1GiSxshnBCG9EUjG8rQ/aK6Ro4wyRNfACkVIkFF
F7ORitQCtxouEhrj68GWGcGALkQLx4JcsWEl9E8tCkanVSUXqF6Pjpe+5vepSRfy
Y4r5OY0imwKBgQDITT87EWk7EWTCPOK1Mf9rc/998WdQoNFz3yMMWXjV7y6WMeuT
8tzjxrak0bYLN2+cN6fMT3Jz9VOB2ujkIpVOPE+vxbz2mZvxDWEbWwG6//ine4ZV
Ae+VnKcp6a9yHa3eBEZuasb3uFhtfiFGI5I7H8ysm/KucE60eu1WCsPrIQKBgCGY
+qW0ULw7+6FNSjYaFqJgF1lh+KltecagowC1jeSnPLf7QzkREE67Cfyd8GRn9OqE
Umup/p++0M1URxfUcnE5S7gWzzZyYCdnjwLPKd9Rq9WEYkMgI8gJy9p8Xpu5WfIf
lKSqR2g561TSTUVnJ2dccJv9cQcldpweFRU2pV8BAoGBAJEkfLuvLiL1YdLk6H+r
HdcY/pLCH6jNVR+6JjwgROqhZrE5nqxAv9AggXzsNC4yHVL4NU7BPzbxoc/QDMsA
PtRVbWDY3hW2BmbBu438sZE769dv8GdTHO0TQUhbarpCTNStlMflBKZOgNIrtiCB
AsciyFJ4dfYx/58hkbfiyyCD
-----END PRIVATE KEY-----`;
const pkcs1 = `-----BEGIN RSA PRIVATE KEY-----
MIIEpAIBAAKCAQEAlBwwMBUF50DctI21lQLIUJmIffOqOtRbaAIeTe+DFfhYBAxZ
azyhbre9BoddT2+YmfjVx0bLQV9CcqRIEMcGm+J88Tv0UM7XOvew9sUr0ucLDDcK
VZxLl1irJCbukWop/hO8fmXcllRNcHcdR6GlcE1GZ0/6nXqASDwwQt7gPjWTV5+m
Uv15GiLLkn4Fcezrqagg2lpzAliEG7AxVnPfjziKilNie3xMd7dC+htcUJIfQ65H
Ba9YkzGmzDIxNpkVraOqykl+2vls31NzJOqpQGGcwds+SQOiLnuJB7xNThX3BgZB
04Cmul+keOzrk0RAQhrm95YeEyj0rz+ZCQwvOwIDAQABAoIBAALpZtwSXh1d3Qy3
7nsDA33yV+cZCgMy4EXSru8GNS9n7ygtaFsA5aPZ5KKPMwpkS2tRZpMU2cKfgijL
DRpnhn88eRegVP6sFDojkgVSN7jvgAIsNKVOQ+WyQXxnAkwXmRgr8TSYjYhpPVhn
dY34+mYllT3RVN6ddIHt5Y+Qs7QEmAG+WagzQsjB3W3Aul0y5m+tnTSWrvkFRRtU
r/Pw7QWl2707TzkW9uz1kXjsx2LX2qoPWFT/zwXy00qTP9X5gISIqEMMOPx2VwYB
Wu3qWdmpuT75fH/+7h/ZfgHfWGd82nXj7qwAviqMpi308XSKwvs0pvBfpgW7XA0w
NoXCSOECgYEAyJPC5xL55VtcltIT+wb6CmEGrUMhmLY5bqgPWNJmVPuP+m6SNrN1
OmTngAPcNHu510MaWB/h2OwxlGsD82sZrL6sNfQuoIxjWTNVAUmPqPNwSX26hmD8
T0PLWEKIfUCrd06ex+Sz5QnwmnxD9+YHVz9c064223VI6yNhHbtwH+ECgYEAvQkP
cY9DLUpe4qhXSIi4L57OoDRwxyr4tJ/cKVS3buHJ1DgoiOKq5YYra8dRoksbIZwQ
hvRFIxvK0P2iukaOMMkTXwApFSJBRRezkYrUArcaLhIa4+vBlhnBgC5EC8eCXLFh
JfRPLQpGp1UlF6hej46Xvub3qUkX8mOK+TmNIpsCgYEAyE0/OxFpOxFkwjzitTH/
a3P/ffFnUKDRc98jDFl41e8uljHrk/Lc48a2pNG2CzdvnDenzE9yc/VTgdro5CKV
TjxPr8W89pmb8Q1hG1sBuv/4p3uGVQHvlZynKemvch2t3gRGbmrG97hYbX4hRiOS
Ox/MrJvyrnBOtHrtVgrD6yECgYAhmPqltFC8O/uhTUo2GhaiYBdZYfipbXnGoKMA
tY3kpzy3+0M5ERBOuwn8nfBkZ/TqhFJrqf6fvtDNVEcX1HJxOUu4Fs82cmAnZ48C
zynfUavVhGJDICPICcvafF6buVnyH5SkqkdoOetU0k1FZydnXHCb/XEHJXacHhUV
NqVfAQKBgQCRJHy7ry4i9WHS5Oh/qx3XGP6Swh+ozVUfuiY8IETqoWaxOZ6sQL/Q
IIF87DQuMh1S+DVOwT828aHP0AzLAD7UVW1g2N4VtgZmwbuN/LGRO+vXb/BnUxzt
E0FIW2q6QkzUrZTH5QSmToDSK7YggQLHIshSeHX2Mf+fIZG34ssggw==
-----END RSA PRIVATE KEY-----`;
const spki = `-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAlBwwMBUF50DctI21lQLI
UJmIffOqOtRbaAIeTe+DFfhYBAxZazyhbre9BoddT2+YmfjVx0bLQV9CcqRIEMcG
m+J88Tv0UM7XOvew9sUr0ucLDDcKVZxLl1irJCbukWop/hO8fmXcllRNcHcdR6Gl
cE1GZ0/6nXqASDwwQt7gPjWTV5+mUv15GiLLkn4Fcezrqagg2lpzAliEG7AxVnPf
jziKilNie3xMd7dC+htcUJIfQ65HBa9YkzGmzDIxNpkVraOqykl+2vls31NzJOqp
QGGcwds+SQOiLnuJB7xNThX3BgZB04Cmul+keOzrk0RAQhrm95YeEyj0rz+ZCQwv
OwIDAQAB
-----END PUBLIC KEY-----`;
const message = Buffer.from('rsa known answer');

for (const hash of ['sha256', 'sha384', 'sha512']) {
  const sig = crypto.sign(hash, message, pkcs8);
  console.log(hash, sig.toString('hex'));
  console.log(crypto.sign(hash, message, pkcs1).equals(sig));
  console.log(crypto.verify(hash, message, spki, sig));
  console.log(crypto.verify(hash, Buffer.from('another message'), spki, sig));
  sig[0] ^= 1;
  console.log(crypto.verify(hash, message, spki, sig));
}

const oaepSha1 = 'hFk6qwI0v7XmcSHLFaRKAM/jjGJiNSR60W7SbgWkFB/AENN1VbtvllWeuLRVTbWx6/o24Hu49Twp6B4+PfRRbaH0Q3HVY8aJUFqffK9VMF1TgG0bzpETHz1ijkyn3Vm+6vY+5LFIoNx6CTljgqYjF0FGOYKoAC5gdbUkx0d/nqEx1hVOWEehU3inIbPkfI28bBuEe7PpVznIVl9XTOoZm/2tA7Ha7nldp/fCzZ0WWBgGo4y2KuZe4qB76iXIstYS+CZiMA3eKaMJDn6VGvhKVkyF1e4jXm4mbN657FhMnN+CGCblrY3yPiS+9Hf9Z6MuzjN0kxePKC2qkJQ7/gRxCg==';
const oaepSha256 = 'eD3xy5NEa/Db889zncRL2ynKr+bqH1gtf6wVXnf7sxCpsU2nyP2frl9vBMwSjUEKAQZ7gQfAqxb4kmbIo9IiS33v4svtR36DyeDHdD6nAFzEdmrnP+/Lf5U23Bw146lNz76/GY9jsUUzaqN1W13euy1pvU9SArZbSFk2SNjCV3RJ1Qb1W1j5QFAbG3BvPSWGE+OngD5Ityj3mNR3MGRIHUEb0pj9AC0jZIPvr6mvE7PJF5XYa5/ZVudb5UYxhtMGBSMUP5zx8+bDVc4z2zC/Nujguhg9KfeACKfuLFS1y7ELI4l1yjHq1KRpOO/lJaldH3PCZ/Xp3bWNbBTnEqQPmQ==';
const v15 = 'NqncjCPfCNg/tjpAdl3yyUetmu3mBMsnYO6bvaXHtCVpXqahBhPvp5uJ/ezo34L64xyB0dWRgyMdyEdOdtl2Fp+lCcof+H4ZPCGbNoCXu/xZC2W4NTJhmsANaF5gtm4eyhlIweEOonTgG3BkCPHVe9M3TA7qMd/ysG3c5fgfUVetAqZjFlC78c9hUcYpRWQPCeLlXxhCwrY1Xy0X1gcYOREaHLP1IXIWZetTTEoWDnUhGoWSErQiBHxQtkHRFmiyfy2zgMiE9zof+itcelyEuls92UMPNj4hFReBDBEa6yB8JKbUuEvCgMaXgnO/lkt3gkGL2ivfnRCPpuptyyWy/Q==';
console.log(crypto.privateDecrypt(pkcs8, Buffer.from(oaepSha1, 'base64')).toString());
console.log(crypto.privateDecrypt({ key: pkcs8, oaepHash: 'sha256' }, Buffer.from(oaepSha256, 'base64')).toString());
console.log(crypto.privateDecrypt({ key: pkcs8, padding: crypto.constants.RSA_PKCS1_PADDING }, Buffer.from(v15, 'base64')).toString());

const block = crypto.privateEncrypt(pkcs8, message);
console.log(block.toString('hex'));
console.log(crypto.publicDecrypt(spki, block).toString());

const pair = crypto.generateKeyPairSync('rsa', {
  modulusLength: 2048,
  publicKeyEncoding: { type: 'spki', format: 'pem' },
  privateKeyEncoding: { type: 'pkcs8', format: 'pem' },
});
console.log(crypto.verify('sha256', message, pair.publicKey, crypto.sign('sha256', message, pair.privateKey)));
console.log(crypto.privateDecrypt(pair.privateKey, crypto.publicEncrypt(pair.publicKey, message)).toString());
