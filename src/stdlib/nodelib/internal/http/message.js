'use strict';

// What `_http_common.js`'s parser callbacks do to an `IncomingMessage`, for the
// native HTTP code, which hands over a message it has read whole.

const { IncomingMessage } = require('internal/http/incoming');
const { Socket } = require('net');

// parserOnHeadersComplete
function open(socket, httpVersion, rawHeaders, fields) {
  const message = new IncomingMessage();
  message.client = message.socket = socket ?? new Socket();
  const { 0: major, 1: minor } = httpVersion.split('.');
  message.httpVersionMajor = +major;
  message.httpVersionMinor = +minor;
  message.httpVersion = httpVersion;
  message._addHeaderLines(rawHeaders, rawHeaders.length);
  for (const key in fields) message[key] = fields[key];
  return message;
}

// parserOnBody, then parserOnMessageComplete
function complete(message, body) {
  if (body !== undefined && !message._dumped) message.push(body);
  message.complete = true;
  message.push(null);
}

module.exports = { open, complete };
