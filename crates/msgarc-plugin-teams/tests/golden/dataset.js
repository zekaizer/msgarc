// Synthetic Teams cache content. Invented people, ids and text only.
const A = { tenant: '11111111-1111-4111-8111-111111111111', user: 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa' };
const B = { tenant: '22222222-2222-4222-8222-222222222222', user: 'bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb' };
const ANN = '8:orgid:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
const ANN_B = '8:orgid:bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb';
const DANA = '8:orgid:dddddddd-dddd-4ddd-8ddd-dddddddddddd';
const HANEUL = '8:orgid:cccccccc-cccc-4ccc-8ccc-cccccccccccc';
const NAMES = { [ANN]: 'Ann Example', [ANN_B]: 'Ann Example', [DANA]: 'Dana Example', [HANEUL]: '김하늘' };

const MEETING = '19:meeting_synthetic0001@thread.v2';
const ONE_ON_ONE = '19:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa_dddddddd-dddd-4ddd-8ddd-dddddddddddd@thread.v2';
const CHANNEL = '19:channel_synthetic0001@thread.v2';
const NOTES = '48:notes';

const db = (manager, account, locale) => `Teams:${manager}:react-web-client:${account.tenant}:${account.user}:${locale}`;

function msg(conversationId, id, creator, time, content, more = {}) {
  const { properties = {}, ...rest } = more;
  return {
    id, version: id, clientMessageId: 'c' + id, conversationId, parentMessageId: id, sequenceId: Number(id) % 100000,
    originalArrivalTime: time, clientArrivalTime: time, creator, imDisplayName: NAMES[creator],
    isSentByCurrentUser: creator === ANN || creator === ANN_B, messageType: 'RichText/Html', contentType: 'text',
    content, properties: { composetime: typeof time === 'string' ? time : new Date(time).toISOString(), ...properties }, ...rest,
  };
}
function chain(conversationId, replyChainId, messages) {
  const messageMap = {};
  for (const m of messages) { m.parentMessageId = replyChainId; messageMap[m.id] = m; }
  return { conversationId, replyChainId, latestDeliveryTime: Number(messages[messages.length - 1].id), messageMap };
}
const put = (database, store, value) => ({ database, store, op: 'put', value });
const del = (database, store, key) => ({ database, store, op: 'delete', key });

const conversations = account => [
  { id: MEETING, type: 'Meeting', threadProperties: { topic: '주간 동기화' }, lastMessageTimeUtc: 1795000000000 },
  { id: ONE_ON_ONE, type: 'Chat', threadProperties: {}, chatTitle: { shortTitle: 'Dana Example', longTitle: 'Dana Example', hasUnknownUserInShortTitle: false }, lastMessageTimeUtc: 1795000000000 },
  { id: CHANNEL, type: 'Space', threadProperties: { topic: 'General', spaceThreadTopic: 'Synthetic team' }, lastMessageTimeUtc: 1795000000000 },
  { id: NOTES, type: 'StreamOfNotes', threadProperties: {}, lastMessageTimeUtc: 1795000000000 },
];
const profiles = [
  { mri: ANN, displayName: 'Ann Example', email: 'ann@example.com' },
  { mri: DANA, displayName: 'Dana Example', email: 'dana@example.com' },
  { mri: HANEUL, displayName: '김하늘', email: 'haneul@example.com' },
];

const RC_A = db('replychain-manager', A, 'en-us'), CV_A = db('conversation-manager', A, 'en-us'), PF_A = db('profiles', A, 'en-us');
const RC_A_KO = db('replychain-manager', A, 'ko-kr'), CV_A_KO = db('conversation-manager', A, 'ko-kr');
const RC_B = db('replychain-manager', B, 'en-us'), CV_B = db('conversation-manager', B, 'en-us');

const plain = msg(ONE_ON_ONE, '1790000000001', DANA, '2026-09-21T01:13:20.001Z', 'Lunch at noon?', { messageType: 'Text' });
const rich = msg(ONE_ON_ONE, '1790000000002', ANN, '2026-09-21T01:14:00.000Z',
  '<p>Sure &amp; thanks, <span itemtype="http://schema.skype.com/Mention" itemscope itemid="0">Dana Example</span>!</p><p>See you <img itemtype="http://schema.skype.com/Emoji" alt="🙂" src="https://example.com/e.png"><br>at the door</p>',
  { properties: { mentions: [{ mri: DANA, displayName: 'Dana Example' }] } });
const korean = msg(MEETING, '1790000100001', HANEUL, '2026-09-21T03:00:00.000Z', '<p>회의 자료 공유합니다</p>',
  { properties: { files: [{ fileName: '주간보고.pptx', fileInfo: { fileUrl: 'https://example.com/sites/synthetic/report.pptx' } }] } });
const numericTime = msg(MEETING, '1790000100002', ANN, 1790000100002, '<p>Got it</p>');
const toEdit = msg(MEETING, '1790000100003', ANN, '2026-09-21T03:05:00.000Z', '<p>The draft is ready</p>');
const edited = msg(MEETING, '1790000100003', ANN, '2026-09-21T03:05:00.000Z', '<p>The final version is ready</p>', { version: '1790000900000', properties: { edittime: '1790000900000' } });
const toDelete = msg(MEETING, '1790000100004', HANEUL, '2026-09-21T03:06:00.000Z', '<p>Wrong window, sorry</p>');
const deleted = msg(MEETING, '1790000100004', HANEUL, '2026-09-21T03:06:00.000Z', '', { version: '1790000910000', properties: { deletetime: '1790000910000' } });
const call = msg(MEETING, '1790000100005', ANN, '2026-09-21T04:00:00.000Z', '<ended/><partlist alt="" count="2"></partlist>', { messageType: 'Event/Call' });
const added = msg(MEETING, '1790000100006', ANN, '2026-09-21T04:01:00.000Z', '<addmember><eventtime>1790000100006</eventtime><target>' + DANA + '</target></addmember>', { messageType: 'ThreadActivity/AddMember' });
const quoted = msg(ONE_ON_ONE, '1790000000003', DANA, '2026-09-21T01:20:00.000Z',
  '<blockquote itemscope itemtype="http://schema.skype.com/Reply" itemid="1790000000002"><strong itemprop="mri" itemid="' + ANN + '">Ann Example</strong><span itemprop="time" itemid="1790000000002"></span><p itemprop="preview">Sure &amp; thanks</p></blockquote><p>Great, booked a table</p>');
const post = msg(CHANNEL, '1790000200001', DANA, '2026-09-22T00:00:00.000Z', '<p>Release plan for the autumn</p>', { properties: { subject: 'Release plan' } });
const reply1 = msg(CHANNEL, '1790000200002', ANN, '2026-09-22T00:10:00.000Z', '<p>Looks good to me</p>');
const reply2 = msg(CHANNEL, '1790000200003', HANEUL, '2026-09-22T00:20:00.000Z', '<p>일정 확인했습니다</p>');
const purged = msg(CHANNEL, '1790000300001', DANA, '2026-08-01T00:00:00.000Z', '<p>An old post the client purged</p>');
const noteA = msg(NOTES, '1790000400001', ANN, '2026-09-23T00:00:00.000Z', '<p>Note in the first tenant</p>');
const noteB = msg(NOTES, '1790000400001', ANN_B, '2026-09-23T00:00:00.000Z', '<p>Note in the second tenant</p>');
const medium = msg(ONE_ON_ONE, '1790000000004', ANN, '2026-09-24T00:00:00.000Z', '<p>' + 'A medium paragraph of synthetic text. '.repeat(250) + '</p>');
const large = msg(ONE_ON_ONE, '1790000000005', DANA, '2026-09-25T00:00:00.000Z', '<p>' + '큰 본문을 가진 합성 메시지입니다. '.repeat(9000) + '</p>');
const late = msg(ONE_ON_ONE, '1790000000006', ANN, '2026-09-26T00:00:00.000Z', '<p>Written in the last pass</p>');
// Text that Snappy cannot shrink, so that Chromium moves the value into a blob file.
function noise(length, seed) {
  let state = seed, out = '';
  while (out.length < length) { state ^= state << 13; state ^= state >>> 17; state ^= state << 5; out += (state >>> 0).toString(36); }
  return out.slice(0, length);
}
const huge = msg(ONE_ON_ONE, '1790000000007', DANA, '2026-09-27T00:00:00.000Z', '<p>' + noise(70000, 0x2545f491) + '</p>');
// Below the size at which a value moves to a blob file, above the 32 KiB of a log block.
const wideInTable = msg(ONE_ON_ONE, '1790000000008', ANN, '2026-09-28T00:00:00.000Z', '<p>' + noise(40000, 0x1234567) + '</p>');
const wideInLog = msg(ONE_ON_ONE, '1790000000009', DANA, '2026-09-29T00:00:00.000Z', '<p>' + noise(40000, 0x7654321) + '</p>');
// Records of a store the plugin does not read. They fill LevelDB's write buffer, so that it writes a table file.
const FILL = 'filler:synthetic';
const filler = Array.from({ length: 3000 }, (_, i) => put(FILL, 'filler', { id: i, text: 'a'.repeat(2100) }));
const copyOnly = msg(CHANNEL, '1790000200004', DANA, '2026-09-22T00:30:00.000Z', '<p>Only in the second store</p>');

window.PASSES = [
  [
    ...conversations(A).map(c => put(CV_A, 'conversations', c)),
    ...conversations(A).map(c => put(CV_A_KO, 'conversations', c)),
    put(CV_B, 'conversations', conversations(B)[3]),
    ...profiles.map(p => put(PF_A, 'profiles', p)),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, plain.id, [plain])),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, rich.id, [rich])),
    put(RC_A, 'replychains', chain(MEETING, korean.id, [korean])),
    put(RC_A, 'replychains', chain(MEETING, numericTime.id, [numericTime])),
    put(RC_A, 'replychains', chain(MEETING, toEdit.id, [toEdit])),
    put(RC_A, 'replychains', chain(MEETING, toDelete.id, [toDelete])),
    put(RC_A, 'replychains', chain(CHANNEL, post.id, [post, reply1])),
    put(RC_A, 'replychains', chain(CHANNEL, purged.id, [purged])),
    put(RC_A, 'replychains', chain(NOTES, noteA.id, [noteA])),
    put(RC_B, 'replychains', chain(NOTES, noteB.id, [noteB])),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, wideInTable.id, [wideInTable])),
    put(RC_A_KO, 'replychains', chain(ONE_ON_ONE, plain.id, [plain])),
    put(RC_A_KO, 'replychains', chain(MEETING, korean.id, [korean])),
  ],
  filler,
  [
    put(RC_A, 'replychains', chain(MEETING, edited.id, [edited])),
    put(RC_A, 'replychains', chain(MEETING, deleted.id, [deleted])),
    del(RC_A, 'replychains', [CHANNEL, purged.id]),
    put(RC_A, 'replychains', chain(CHANNEL, post.id, [post, reply1, reply2])),
    put(RC_A, 'replychains-2', chain(CHANNEL, post.id, [post, copyOnly])),
    put(RC_A, 'replychains', chain(MEETING, call.id, [call])),
    put(RC_A, 'replychains', chain(MEETING, added.id, [added])),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, quoted.id, [quoted])),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, medium.id, [medium])),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, large.id, [large])),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, huge.id, [huge])),
    put(RC_A, 'replychains', chain(ONE_ON_ONE, wideInLog.id, [wideInLog])),
  ],
  [
    put(RC_A, 'replychains', chain(ONE_ON_ONE, late.id, [late])),
  ],
];
window.STORES = {
  replychains: ['conversationId', 'replyChainId'], 'replychains-2': ['conversationId', 'replyChainId'],
  conversations: 'id', profiles: 'mri', filler: 'id',
};
