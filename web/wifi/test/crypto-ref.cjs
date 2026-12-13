// Independent re-implementation of the frame encryption with node's own
// crypto (OpenSSL), used to cross-check the Rust implementation and the
// construction written down in the design document.
//
//   node crypto-ref.cjs <device-public-hex> <ephemeral-secret-hex> <ssid-hex> <password-hex>
//   -> prints the frame as hex
'use strict';
const crypto = require('crypto');

const b64u = (b) => Buffer.from(b).toString('base64url');
const [pkHex, ephHex, ssidHex, pwHex] = process.argv.slice(2);
const devicePk = Buffer.from(pkHex, 'hex');
const eph = Buffer.from(ephHex, 'hex');
const ssid = Buffer.from(ssidHex || '', 'hex');
const password = Buffer.from(pwHex || '', 'hex');

// page key pair from the 32 secret bytes (clamping is done by X25519 itself): an X25519 PKCS#8
// document is a fixed 16-byte prefix and the raw secret
const PKCS8_X25519 = Buffer.from('302e020100300506032b656e04220420', 'hex');
const priv = crypto.createPrivateKey({ key: Buffer.concat([PKCS8_X25519, eph]), format: 'der', type: 'pkcs8' });
const pagePk = Buffer.from(crypto.createPublicKey(priv).export({ format: 'jwk' }).x, 'base64url');
const pub = crypto.createPublicKey({ key: { kty: 'OKP', crv: 'X25519', x: b64u(devicePk) }, format: 'jwk' });
const shared = crypto.diffieHellman({ privateKey: priv, publicKey: pub });

const info = Buffer.concat([devicePk, pagePk, Buffer.from([ssid.length]), ssid]);
const okm = Buffer.from(crypto.hkdfSync('sha256', shared, Buffer.from('m5grok-sonic/v1'), info, 44));
const key = okm.subarray(0, 32);
const nonce = okm.subarray(32, 44);

const bucket = [16, 32, 48, 65].find((b) => b > password.length);
const pt = Buffer.alloc(bucket);
pt[0] = password.length;
password.copy(pt, 1);

const cipher = crypto.createCipheriv('chacha20-poly1305', key, nonce, { authTagLength: 16 });
cipher.setAAD(Buffer.concat([Buffer.from([ssid.length]), ssid]));
const ct = Buffer.concat([cipher.update(pt), cipher.final()]);
const tag = cipher.getAuthTag().subarray(0, 8);
console.log(Buffer.concat([pagePk, ct, tag]).toString('hex'));
