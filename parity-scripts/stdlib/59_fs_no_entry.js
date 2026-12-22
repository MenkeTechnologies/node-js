// `throwIfNoEntry: false` answers `undefined` for a path that is not there.
const fs = require('fs');
const t = (n, f) => { try { console.log(n, f()); } catch (e) { console.log(n, e.code, e.message); } };
const none = { throwIfNoEntry: false };
t('stat', () => fs.statSync('/no/such/file', none));
t('lstat', () => fs.lstatSync('/no/such/file', none));
t('through a file', () => fs.statSync('/etc/hosts/x', none));
t('present', () => fs.statSync('/etc/hosts', none).isFile());
t('default', () => fs.statSync('/no/such/file'));
t('true', () => fs.lstatSync('/no/such/file', { throwIfNoEntry: true }));
t('undefined', () => fs.statSync('/no/such/file', { throwIfNoEntry: undefined }));
t('null', () => fs.statSync('/no/such/file', { throwIfNoEntry: null }));
fs.stat('/no/such/file', none, (e, s) => { console.log('async', e && e.code, s);
  fs.promises.stat('/no/such/file', none).then((s) => console.log('promise', s), (e) => console.log('promise', e.code)); });
