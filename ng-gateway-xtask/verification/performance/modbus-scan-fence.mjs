// A measured mapping route ends after a whole physical scan and before the next read reaches the peer.
import { Transform } from 'node:stream';

const EMPTY = Buffer.alloc(0);

export class ModbusScanFence {
  constructor(points) {
    this.points = points;
    this.forwarded = 0;
    this.held = false;
    this.capture = undefined;
    this.failure = undefined;
  }

  open() {
    if (this.failure) throw this.failure;
    if (this.capture) throw new Error('A physical scan cut is not yet complete');
    this.held = false;
  }

  park() {
    if (this.failure) throw this.failure;
    if (this.held || this.capture) throw new Error('The physical input already has a cut');
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.cancel(new Error('The independent input did not reach the next complete scan'));
      }, 5_000);
      this.capture = {resolve, reject, timer, next: 0};
    });
  }

  cancel(error) {
    if (this.capture) {
      clearTimeout(this.capture.timer);
      this.capture.reject(error);
      this.capture = undefined;
    }
  }

  forward(frame) {
    if (this.failure) throw this.failure;
    const address = frame.readUInt16BE(8);
    const quantity = frame.readUInt16BE(10);
    if (frame[6] !== 1 || frame[7] !== 3 || quantity === 0 || quantity > 125 || address + quantity > this.points) {
      throw new Error('The physical mapping gate expected a registered holding-register read');
    }
    if (this.held) return false;
    const cut = this.capture;
    if (cut && address === 0 && cut.firstRead !== undefined) {
      if (cut.next !== this.points) throw new Error('The source began another scan before covering its final roster');
      this.held = true;
      this.capture = undefined;
      clearTimeout(cut.timer);
      cut.resolve({
        first_read: cut.firstRead, last_read: this.forwarded,
        first_request_ms: cut.started, next_scan_ms: Date.now(),
      });
      return false;
    }
    if (cut && address === 0) {
      cut.firstRead = this.forwarded + 1;
      cut.started = Date.now();
    }
    if (cut && cut.firstRead !== undefined) {
      if (address !== cut.next) throw new Error('Final independent Modbus scan has a gap or repeated register');
      cut.next += quantity;
    }
    this.forwarded++;
    return true;
  }

  // TCP may divide or join ADUs arbitrarily. Retain at most an incomplete 12-byte read request.
  requests() {
    const gate = this;
    let tail = EMPTY;
    return new Transform({
      transform(chunk, _, done) {
        try {
          const bytes = tail.length ? Buffer.concat([tail, chunk]) : chunk;
          let offset = 0;
          while (bytes.length - offset >= 6) {
            if (bytes.readUInt16BE(offset + 2) !== 0 || bytes.readUInt16BE(offset + 4) !== 6) {
              throw new Error('Invalid MBAP framing in the independent mapping input');
            }
            if (bytes.length - offset < 12) break;
            const frame = bytes.subarray(offset, offset + 12);
            if (gate.forward(frame)) this.push(frame);
            offset += 12;
          }
          tail = offset === bytes.length ? EMPTY : Buffer.from(bytes.subarray(offset));
          done();
        } catch (error) {
          gate.failure ??= error;
          gate.cancel(error);
          done(error);
        }
      },
    });
  }
}
