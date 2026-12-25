// Writes v8-vectors.json beside this file: values as V8's ValueSerializer writes them, each with
// what the decoder of `src/v8.rs` is to make of it. Synthetic values only.
//
//   node v8-vectors.mjs
//
// `expect` is stated by hand as JSON: undefined and null are null, a Date is its milliseconds, a
// BigInt its decimal digits, a Map an object, a sparse array an array of its length with null for
// a hole, a Set an array, a boxed primitive the primitive, a regular expression its pattern. `bytes`
// states the bytes of typed arrays.
import { writeFileSync } from 'node:fs';
import v8 from 'node:v8';

// `v8.serialize` writes a typed array as a host object of Node's own. The plain serializer writes
// it as V8 does for a browser: the array buffer, then the view.
function plain(value) {
  const serializer = new v8.Serializer();
  serializer.writeHeader();
  serializer.writeValue(value);
  return serializer.releaseBuffer();
}

const MEETING = '19:meeting_synthetic0001@thread.v2';
const DANA = '8:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd';
const shared = { x: 1 };
const list = [1, 2];
const cycle = { keep: 'yes' };
cycle.self = cycle;
cycle.nested = { back: cycle };
cycle.keyed = new Map([[{ key: 'an object' }, 1], [1.5, cycle]]);
const sparse = [];
sparse[2] = 'y';
sparse[5] = 'x';
const named = [1, 2];
named.label = 'two numbers';
const holey = new Array(3);
holey[0] = 'a';
holey[2] = 'c';
holey.label = 'three letters';
// V8 writes an array it read back as sparse, as Teams would one it reads from the cache and puts.
const again = (value) => v8.deserialize(v8.serialize(value));
const buffer = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]).buffer;
const words = new Uint16Array(buffer, 4, 2);
const later = { after: 'the typed arrays' };
const grown = new ArrayBuffer(4, { maxByteLength: 8 });
new Uint8Array(grown).set([1, 2, 3, 4]);
// The stack of an Error names the file that made it; a stack of its own keeps paths out.
const failure = new Error('a failure nobody reads', { cause: later });
failure.stack = 'Error: a failure nobody reads\n    at synthetic (vectors.mjs:1:1)';
const mistyped = new TypeError('a type nobody reads');
mistyped.stack = 'TypeError: a type nobody reads';

// `reads` names what the test reads the vector as: `value` a JSON value, `views` the typed arrays
// of `bytes` and the fields of `expect`, `keep` the field `keep` alone, `nothing` an error, `chain`
// a reply chain of Teams, of which `expect` states the records.
const vectors = [
  { name: 'scalars', reads: 'value',
    value: { int: 42, negative: -7, zero: 0, double: 1.5, wide: 4294967296, yes: true, no: false, nothing: null, missing: undefined },
    expect: { int: 42, negative: -7, zero: 0, double: 1.5, wide: 4294967296, yes: true, no: false, nothing: null, missing: null } },
  { name: 'one-byte strings', reads: 'value',
    value: { empty: '', ascii: 'plain text', latin: 'café à la crème' },
    expect: { empty: '', ascii: 'plain text', latin: 'café à la crème' } },
  // Keys of growing length move each two-byte string to another offset, odd and even.
  { name: 'two-byte strings', reads: 'value',
    value: { a: '김하늘', ab: '회의 자료', abc: '가', abcd: 'mixed 한글 and 🙂', abcde: '\ud800 alone' },
    expect: { a: '김하늘', ab: '회의 자료', abc: '가', abcd: 'mixed 한글 and 🙂', abcde: '� alone' } },
  { name: 'nested', reads: 'value',
    value: { list: [1, 'two', [3, [4]], { five: 5 }], empty: [], object: { inner: { deep: {} } } },
    expect: { list: [1, 'two', [3, [4]], { five: 5 }], empty: [], object: { inner: { deep: {} } } } },
  { name: 'sparse array', reads: 'value', value: sparse, expect: [null, null, 'y', null, null, 'x'] },
  { name: 'dense array with a named property', reads: 'value', value: named, expect: [1, 2] },
  { name: 'sparse array with a named property', reads: 'value', value: holey, expect: ['a', null, 'c'] },
  { name: 'date', reads: 'value', value: { at: new Date(1790000100002) }, expect: { at: 1790000100002 } },
  { name: 'map', reads: 'value',
    value: new Map([['text', 1], [2, 'number'], [-3, shared]]),
    expect: { text: 1, 2: 'number', '-3': { x: 1 } } },
  { name: 'set', reads: 'value', value: new Set([1, 'two', shared]), expect: [1, 'two', { x: 1 }] },
  { name: 'bigint', reads: 'value',
    value: { big: 123456789012345678901234567890n, negative: -5n, zero: 0n, word: 18446744073709551615n },
    expect: { big: '123456789012345678901234567890', negative: '-5', zero: '0', word: '18446744073709551615' } },
  { name: 'boxed primitives', reads: 'value',
    value: [new Number(3.5), new String('boxed'), new Boolean(true), new Boolean(false), Object(7n), shared, shared],
    expect: [3.5, 'boxed', true, false, '7', { x: 1 }, { x: 1 }] },
  { name: 'regexp', reads: 'value',
    value: { pattern: /ab+c/gi, after: shared, again: shared },
    expect: { pattern: 'ab+c', after: { x: 1 }, again: { x: 1 } } },
  { name: 'back references', reads: 'value',
    value: { first: shared, second: shared, in_list: [shared, list], list, map: new Map([['k', shared]]), date: [new Date(5), later, later] },
    expect: { first: { x: 1 }, second: { x: 1 }, in_list: [{ x: 1 }, [1, 2]], list: [1, 2], map: { k: { x: 1 } },
      date: [5, { after: 'the typed arrays' }, { after: 'the typed arrays' }] } },
  // The object refers to itself in fields that a reader of `keep` alone never follows.
  { name: 'cycle', reads: 'keep', value: cycle, expect: { keep: 'yes' } },
  // Errors and a resizable buffer with a view, in fields that a reader of `keep` alone skips;
  // `keep` refers to the cause of the first Error.
  { name: 'error and resizable buffer', reads: 'keep', plain: true,
    value: { failure, mistyped, grown, part: new Uint8Array(grown, 1, 2), keep: later },
    expect: { keep: { after: 'the typed arrays' } } },
  // The view gets an object id after its buffer's: `second` is a reference to the fourth object.
  { name: 'typed array then a back reference', reads: 'views', plain: true,
    value: { bytes: new Uint8Array(buffer, 2, 3), first: later, second: later },
    bytes: { bytes: [3, 4, 5] },
    expect: { first: { after: 'the typed arrays' }, second: { after: 'the typed arrays' } } },
  { name: 'views of one buffer', reads: 'views', plain: true,
    value: { bytes: words, whole: buffer, other: new Uint8Array(buffer, 0, 1), again: words, first: later, second: later },
    bytes: { bytes: [5, 6, 7, 8], whole: [1, 2, 3, 4, 5, 6, 7, 8], other: [1], again: [5, 6, 7, 8] },
    expect: { first: { after: 'the typed arrays' }, second: { after: 'the typed arrays' } } },
  { name: 'buffer without a view', reads: 'views', plain: true,
    value: { bytes: buffer, first: later, second: later },
    bytes: { bytes: [1, 2, 3, 4, 5, 6, 7, 8] },
    expect: { first: { after: 'the typed arrays' }, second: { after: 'the typed arrays' } } },
  // The forms of a field that `dataset.js` writes in one way only: an id, a version and a deletion
  // mark as numbers, a time as a Date, as a number and as digits, files as JSON text, a version that
  // is no stamp, a field that is null, undefined or absent. The third message has no `id` but its key.
  { name: 'reply chain in other forms', reads: 'chain',
    value: { conversationId: MEETING, replyChainId: '1790000500001', latestDeliveryTime: 1790000500003, messageMap: {
      1790000500001: { id: 1790000500001, version: 1790000500001, originalArrivalTime: new Date(1790000500001), creator: DANA,
        imDisplayName: undefined, fromDisplayNameInToken: 'Dana in the token', messageType: 'RichText/Html', content: '<p>파일 두 개</p>',
        properties: { subject: null, deletetime: 0, files: JSON.stringify([{ fileName: 'notes.txt' }, { title: '주간보고.pptx' }]) } },
      1790000500002: { id: '1790000500002', version: { odd: true }, originalArrivalTime: '1790000500002', creator: DANA,
        imDisplayName: 'Dana Example', messageType: 'Text', content: 'No properties', properties: null },
      1790000500003: { version: 1790000500009, originalArrivalTime: 1790000500003, creator: DANA, imDisplayName: 'Dana Example',
        messageType: 'RichText/Html', content: '', properties: { deletetime: 1790000500009 } },
    } },
    expect: [
      { type: 'item', id: MEETING + '/1790000500001', container: { id: MEETING }, sender: { id: DANA, name: 'Dana in the token' },
        ts: new Date(1790000500001).toISOString(), text: '파일 두 개',
        attachments: [{ name: 'notes.txt' }, { name: '주간보고.pptx' }], extra: { message_type: 'RichText/Html' }, reactions: [] },
      { type: 'item', id: MEETING + '/1790000500002', container: { id: MEETING }, sender: { id: DANA, name: 'Dana Example' },
        ts: new Date(1790000500002).toISOString(), text: 'No properties', reply_to: MEETING + '/1790000500001',
        extra: { message_type: 'Text' }, reactions: [] },
      { type: 'delete', id: MEETING + '/1790000500003' },
    ] },
  // Every array of the chain is sparse: `files`, `emotions` and `users`.
  { name: 'reply chain of sparse arrays', reads: 'chain',
    value: again({ conversationId: MEETING, replyChainId: '1790000600001', latestDeliveryTime: 1790000600001, messageMap: {
      1790000600001: { id: '1790000600001', version: 1790000600001, originalArrivalTime: '1790000600001', creator: DANA,
        imDisplayName: 'Dana Example', messageType: 'RichText/Html', content: '<p>자료 첨부</p>',
        properties: { files: [{ fileName: 'agenda.docx' }, { title: '회의록.txt' }],
          emotions: [{ key: 'like', users: [{ mri: DANA, time: 1790000600002 }] }] } },
    } }),
    expect: [
      { type: 'item', id: MEETING + '/1790000600001', container: { id: MEETING }, sender: { id: DANA, name: 'Dana Example' },
        ts: new Date(1790000600001).toISOString(), text: '자료 첨부',
        attachments: [{ name: 'agenda.docx' }, { name: '회의록.txt' }], extra: { message_type: 'RichText/Html' },
        reactions: [{ key: 'like', sender: { id: DANA }, ts: new Date(1790000600002).toISOString() }] },
    ] },
  // A hole and a null among the files: V8 writes an array with a hole as sparse, one without as
  // dense.
  { name: 'reply chain with holes in its files', reads: 'chain',
    value: { conversationId: MEETING, replyChainId: '1790000700001', latestDeliveryTime: 1790000700002, messageMap: {
      1790000700001: { id: '1790000700001', originalArrivalTime: '1790000700001', creator: DANA, imDisplayName: 'Dana Example',
        messageType: 'RichText/Html', content: '<p>자료 두 개</p>',
        properties: { files: [, null, { fileName: 'agenda.docx' }, , { title: '회의록.txt' }] } },
      1790000700002: { id: '1790000700002', originalArrivalTime: '1790000700002', creator: DANA, imDisplayName: 'Dana Example',
        messageType: 'RichText/Html', content: '<p>회의록</p>', properties: { files: [null, { fileName: 'minutes.docx' }] } },
    } },
    expect: [
      { type: 'item', id: MEETING + '/1790000700001', container: { id: MEETING }, sender: { id: DANA, name: 'Dana Example' },
        ts: new Date(1790000700001).toISOString(), text: '자료 두 개',
        attachments: [{ name: 'agenda.docx' }, { name: '회의록.txt' }], extra: { message_type: 'RichText/Html' }, reactions: [] },
      { type: 'item', id: MEETING + '/1790000700002', container: { id: MEETING }, sender: { id: DANA, name: 'Dana Example' },
        ts: new Date(1790000700002).toISOString(), text: '회의록', reply_to: MEETING + '/1790000700001',
        attachments: [{ name: 'minutes.docx' }], extra: { message_type: 'RichText/Html' }, reactions: [] },
    ] },
  // `v8.serialize` writes the typed array as a host object.
  { name: 'host object', reads: 'nothing',
    value: { secret: 'a text nobody may print', bytes: new Uint8Array([1, 2, 3]) }, expect: null },
];

const lines = vectors.map(({ name, reads, value, expect, bytes, plain: asPlain }) =>
  JSON.stringify({ name, reads, hex: (asPlain ? plain(value) : v8.serialize(value)).toString('hex'), expect, bytes }));
writeFileSync(new URL('v8-vectors.json', import.meta.url), '[\n' + lines.join(',\n') + '\n]\n');
