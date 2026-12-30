//! Two people, Alice and Bob, each with a computer and an agent of their own,
//! work in personal Spaces and in a shared group Space. Every device has its
//! own folder and its own copy of the access rules; they meet only over
//! sockets where both ends prove their keys. The agents are real Kodama
//! sessions with a scripted model, so a run costs nothing and ends the same.

use kide::auth::{PeerKey, Secret};
use kide::change::Rescan;
use kide::folder::{Folder, net, pull::Pulling, pull::pull, scan::scan};
use kide::hash::{Hash, h};
use kide::load::read_manifest;
use kide::names::Platform;
use kide::resolve::DecisionTable;
use kide::transport::{Mutual, Server, Tcp};
use kide_spaces::*;
use kodama::agent::{AgentSession, StopReason};
use kodama::budget::{Budget, Usage};
use kodama::together::{ChatClient, ChatError, ChatEvent, ChatMessage, ChatResponse};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A model that says what the script has next.
struct Script(Mutex<VecDeque<String>>, Budget);

impl ChatClient for Script {
    fn chat(
        &self,
        _: &[ChatMessage],
        _: &AtomicBool,
        on_event: &mut dyn FnMut(ChatEvent),
    ) -> std::result::Result<ChatResponse, ChatError> {
        let text = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted reply");
        on_event(ChatEvent::TextDelta(text.clone()));
        Ok(ChatResponse {
            cache_reported: true,
            truncated: false,
            text,
            reasoning: String::new(),
            usage: Usage::default(),
            cost_usd: 0.0,
            budget: self.1.snapshot(),
        })
    }
    fn model(&self) -> &str {
        "scripted"
    }
    fn context_window(&self) -> u64 {
        100_000
    }
    fn budget(&self) -> &Budget {
        &self.1
    }
}

fn key(name: &str) -> KeySigner {
    KeySigner::from_bytes(&h(name.as_bytes()).0).unwrap()
}

fn device(person: &str, what: &str) -> DeviceSigner {
    DeviceSigner {
        key: key(&format!("{person}'s {what}")),
        person: key(person).public_key(),
    }
}

/// When things are signed: later is later.
fn now() -> u64 {
    static AT: AtomicU64 = AtomicU64::new(1000);
    AT.fetch_add(1, Ordering::Relaxed)
}

fn role(k: &KeySigner, role: Role) -> RuleOp {
    RuleOp::MemberAdd {
        key: k.public_key(),
        role,
        meta: BTreeMap::new(),
    }
}

/// A person's computer, with an agent that signs with a key of its own.
struct Computer {
    name: String,
    at: PathBuf,
    person: KeySigner,
    laptop: DeviceSigner,
    agent: DeviceSigner,
    spaces: Arc<KideSpaces>,
    folders: BTreeMap<SpaceId, Folder>,
}

impl Computer {
    fn new(top: &Path, name: &str) -> Computer {
        let person = key(name);
        let (laptop, agent) = (device(name, "laptop"), device(name, "agent"));
        let spaces = Arc::new(KideSpaces::new());
        // Neither may change who has access: that takes the person.
        for d in [&laptop, &agent] {
            let scope = DeviceScope::Write;
            let accept = devices::accept(&person.public_key(), None, scope, d).unwrap();
            spaces
                .add_device(d.public_key(), None, scope, accept, now(), &person)
                .unwrap();
        }
        Computer {
            name: name.into(),
            at: top.join(name),
            person,
            laptop,
            agent,
            spaces,
            folders: BTreeMap::new(),
        }
    }

    /// The key of the person's laptop or agent, to sign with.
    fn device(&self, what: &str) -> DeviceSigner {
        device(&self.name, what)
    }

    fn folder(&mut self, id: SpaceId, name: &str) -> PathBuf {
        let root = self.at.join(name);
        fs::create_dir_all(root.join("main")).unwrap();
        Folder::init(&root).unwrap();
        self.folders.insert(id, Folder::open(&root).unwrap());
        root
    }

    fn root(&self, id: SpaceId) -> PathBuf {
        self.folders[&id].root.clone()
    }

    fn text(&self, id: SpaceId, path: &str) -> Option<String> {
        fs::read_to_string(self.root(id).join("main").join(path)).ok()
    }

    fn write(&self, id: SpaceId, path: &str, text: &str) {
        fs::write(self.root(id).join("main").join(path), text).unwrap();
    }

    /// Records what is on disk, unsigned.
    fn scan(&mut self, id: SpaceId) -> Hash {
        let folder = self.folders.get_mut(&id).unwrap();
        let ws = folder.workspace();
        scan(folder, &ws, &mut Rescan, &Platform::current())
            .unwrap()
            .head
    }

    /// Signs what is new in the folder, as `by`.
    fn sign(&mut self, id: SpaceId, by: &dyn Signer) -> kide_spaces::Result<()> {
        let head = self.scan(id);
        let entries = read_manifest(&*self.folders[&id].store, &head).unwrap();
        self.spaces.sign_snapshot(&id, &entries, now(), by)?;
        self.scan(id);
        Ok(())
    }

    /// The person's agent does one task in the Space; its script stands for
    /// the model. What it changed is signed with the agent's key.
    fn agent(&mut self, id: SpaceId, task: &str, script: &str) {
        let replies = [
            format!("```echo\nread 'plan.md'\n{script}\n```"),
            "```echo\nfinish 'done'\n```".into(),
        ];
        let model = Script(Mutex::new(replies.into()), Budget::with_logging(0.1, false));
        // Only the content: neither Kide's own state nor the signed records.
        let mut session =
            AgentSession::new(self.root(id).join("main"), Arc::new(model)).echo_only();
        let stop = session
            .run_turn(task, Arc::default(), Arc::new(|_| {}))
            .unwrap();
        assert_eq!(stop, StopReason::EndTurn);
        let agent = self.device("agent");
        self.sign(id, &agent).unwrap();
    }

    /// Gets `id` from another computer: both prove their keys, the other
    /// serves only who may read, and this one takes only what is allowed.
    fn pull(&mut self, id: SpaceId, from: &Computer, everyone: bool) -> kide::Result<()> {
        let scope: EveryoneScope = Arc::new(move |_| everyone);
        let head = from.folders[&id].head;
        let mut served = net::served(from.folders[&id].store.clone(), move || head);
        served.reads = Some(spaces_read_rule(from.spaces.clone(), id, scope.clone()));
        let (spaces, asks) = (from.spaces.clone(), self.laptop.public_key());
        let allowed = move |_| {
            let actor = Actor::Peer {
                key: asks,
                in_everyone_scope: scope(&asks),
            };
            let may = spaces.access(&actor, &id).is_ok_and(|a| a.can_read());
            may.then_some(asks).into_iter().collect::<Vec<PeerKey>>()
        };
        let secret = |k: &DeviceSigner| Arc::new(Secret::from_bytes(&k.key.to_bytes()).unwrap());
        let server = Server::mutual(
            "127.0.0.1:0".parse().unwrap(),
            Box::new(allowed),
            secret(&from.laptop),
            served,
        )?;
        let over = Mutual {
            tcp: Tcp::default(),
            key: secret(&self.laptop),
            server: from.laptop.public_key(),
        };
        let folder = self.folders.get_mut(&id).unwrap();
        let peer = Some(from.laptop.public_key());
        let mut review = spaces_review_pull(&self.spaces, id, folder.store.clone(), peer, everyone);
        let ws = folder.workspace();
        let with = Pulling {
            ws: &ws,
            source: &mut Rescan,
            resolver: &DecisionTable,
            transport: &over,
            platform: &Platform::current(),
            review: Some(review.as_mut()),
        };
        pull(folder, with, &server.addr().to_string()).map(|_| ())
    }

    /// Joins a Space someone invited to: its creation record, then a pull.
    fn join(&mut self, id: SpaceId, name: &str, from: &Computer, everyone: bool) {
        let create = from.spaces.export_create(&id).unwrap();
        self.spaces.ingest_create(&create).unwrap();
        self.folder(id, name);
        self.pull(id, from, everyone).unwrap();
        self.spaces.attach_folder(&id, &self.root(id)).unwrap();
        self.scan(id);
    }

    fn change(&mut self, id: SpaceId, op: RuleOp) -> kide_spaces::Result<()> {
        self.spaces.apply_rule(&id, now(), op, &self.person)?;
        self.scan(id);
        Ok(())
    }

    /// Who signed what is in the Space: person and, if any, device.
    fn authors(&self, id: SpaceId) -> BTreeSet<(PeerKey, Option<PeerKey>)> {
        let all = self.spaces.snapshots(&id).unwrap();
        all.values().map(|s| (s.author, s.device)).collect()
    }
}

/// `to` learns which laptop and agent act for `about`, as when people add each other.
fn introduce(about: &Computer, to: &Computer) {
    let list = about.spaces.export_devices(&about.person.public_key());
    let mut records: Vec<_> = list.values().collect();
    // Each record follows an earlier one, but they come in no order.
    while !records.is_empty() {
        let before = records.len();
        records.retain(|record| to.spaces.ingest_device(record).is_err());
        assert!(records.len() < before, "a device record is missing");
    }
}

/// Both get what the other has, until nothing more changes.
fn meet(id: SpaceId, a: &mut Computer, b: &mut Computer) {
    for _ in 0..2 {
        a.pull(id, b, false).unwrap();
        a.scan(id);
        b.pull(id, a, false).unwrap();
        b.scan(id);
    }
}

fn conflict_copies(c: &Computer, id: SpaceId) -> Vec<String> {
    let names = fs::read_dir(c.root(id).join("main")).unwrap();
    let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
    names.filter(|n| n.contains(".kide-conflict-")).collect()
}

fn main() {
    let top = std::env::temp_dir().join(format!("kodama-shared-space-{}", std::process::id()));
    fs::create_dir_all(&top).unwrap();
    struct Clean(PathBuf);
    impl Drop for Clean {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _clean = Clean(top.clone());
    let [mut alice, mut bob, mut vera, mut eve] =
        ["alice", "bob", "vera", "eve"].map(|n| Computer::new(&top, n));

    // Alice, Bob and Vera know each other. Nobody knows Eve.
    for (one, other) in [(&alice, &bob), (&alice, &vera), (&bob, &vera)] {
        introduce(one, other);
        introduce(other, one);
    }
    introduce(&alice, &eve);

    // Personal Spaces, and a group of Alice's with Bob and a viewer.
    let own = |c: &mut Computer| {
        let spec = CreateSpace {
            owner: IdentityId::Key(c.person.public_key()),
            parent: None,
            nonce: [7; 16],
            created_at: now(),
        };
        let id = c.spaces.create_space(spec, &c.person).unwrap();
        let root = c.folder(id, "personal");
        c.spaces.attach_folder(&id, &root).unwrap();
        c.scan(id);
        id
    };
    let alices = own(&mut alice);
    own(&mut bob);
    let admins = vec![alice.person.public_key()];
    let group = alice
        .spaces
        .create_group(admins, None, [1; 16], now(), &alice.person)
        .unwrap();
    let root = alice.folder(group, "group");
    alice.spaces.attach_folder(&group, &root).unwrap();
    alice
        .change(group, role(&bob.person, Role::Editor))
        .unwrap();
    alice
        .change(group, role(&vera.person, Role::Viewer))
        .unwrap();
    alice.write(
        group,
        "plan.md",
        "# Plan\n\nFirst step\n\nMiddle\n\nLast step\n",
    );
    alice.write(group, "code.rs", "fn a() {}\n\nfn mid() {}\n\nfn b() {}\n");
    let by = alice.device("laptop");
    alice.sign(group, &by).unwrap();
    bob.join(group, "group", &alice, false);
    vera.join(group, "group", &alice, false);
    assert_eq!(bob.text(group, "plan.md"), alice.text(group, "plan.md"));
    // A personal Space is its owner's alone, and a group its members'.
    for (id, name) in [(alices, "alices"), (group, "group")] {
        let create = alice.spaces.export_create(&id).unwrap();
        let other = if id == group { &mut eve } else { &mut bob };
        other.spaces.ingest_create(&create).unwrap();
        other.folder(id, name);
        assert!(other.pull(id, &alice, false).is_err());
        assert_eq!(other.text(id, "plan.md"), None);
    }
    println!("personal and group Spaces: only members connect");

    // Both agents work while the computers are apart.
    alice.agent(group, "Improve the first step", "edit 'plan.md', 'First step', 'First step, by the agent of alice'\ncreate 'alice.md', 'notes of alice'");
    bob.agent(group, "Improve the last step", "edit 'plan.md', 'Last step', 'Last step, by the agent of bob'\ncreate 'bob.md', 'notes of bob'");
    meet(group, &mut alice, &mut bob);
    let plan = alice.text(group, "plan.md").unwrap();
    assert!(
        plan.contains("agent of alice") && plan.contains("agent of bob"),
        "{plan}"
    );
    assert_eq!(bob.text(group, "plan.md").unwrap(), plan);
    assert!(alice.text(group, "bob.md").is_some() && bob.text(group, "alice.md").is_some());
    for c in [&alice, &bob] {
        let signed = c.authors(group);
        for p in [&alice, &bob] {
            let agent = (p.person.public_key(), Some(p.agent.public_key()));
            assert!(
                signed.contains(&agent),
                "each change names the person and their agent"
            );
        }
    }
    println!("two agents edit apart, and both edits are in the merged file");

    // The same place, at once. In prose both versions stay in the file. Of code
    // one is kept as a copy beside it, since both together would mean nothing.
    for c in [&mut alice, &mut bob] {
        let name = c.name.clone();
        let script = format!(
            "edit 'plan.md', 'Middle', 'Middle of {name}'\nread 'code.rs'\nedit 'code.rs', 'fn mid() \\{{}}', 'fn mid() \\{{ {name}() }}'"
        );
        c.agent(group, "Work on the middle", &script);
    }
    meet(group, &mut alice, &mut bob);
    let plan = alice.text(group, "plan.md").unwrap();
    assert!(
        plan.contains("Middle of alice") && plan.contains("Middle of bob"),
        "{plan}"
    );
    let copies = conflict_copies(&alice, group);
    assert_eq!(copies.len(), 1);
    assert_eq!(copies, conflict_copies(&bob, group));
    let both = alice.text(group, "code.rs").unwrap() + &alice.text(group, &copies[0]).unwrap();
    assert!(both.contains("alice()") && both.contains("bob()"), "{both}");
    // Bob's agent settles both.
    let kept = if alice.text(group, "code.rs").unwrap().contains("alice()") {
        "alice"
    } else {
        "bob"
    };
    let script = format!(
        "edit 'plan.md', 'Middle of alice', 'Middle of both'\nedit 'plan.md', 'Middle of bob\\n', ''\nread 'code.rs'\nedit 'code.rs', '{kept}()', 'alice(); bob()'"
    );
    bob.agent(group, "Settle", &script);
    fs::remove_file(bob.root(group).join("main").join(&copies[0])).unwrap();
    let by = bob.device("laptop");
    bob.sign(group, &by).unwrap();
    meet(group, &mut alice, &mut bob);
    assert!(conflict_copies(&alice, group).is_empty());
    let plan = alice.text(group, "plan.md").unwrap();
    assert!(
        plan.contains("Middle of both") && !plan.contains("Middle of bob"),
        "{plan}"
    );
    let code = alice.text(group, "code.rs").unwrap();
    assert!(code.contains("fn mid() { alice(); bob() }"), "{code}");
    println!("a conflict keeps both versions until an agent settles it");

    // A draft in a personal Space is private until its owner publishes it.
    alice.write(alices, "plan.md", "My own plan\n");
    alice.agent(
        alices,
        "Draft an idea",
        "create 'idea.md', 'an idea of alice'",
    );
    assert!(bob.pull(alices, &alice, false).is_err());
    meet(group, &mut alice, &mut bob);
    assert_eq!(bob.text(group, "idea.md"), None, "a draft is private");
    let idea = alice.text(alices, "idea.md").unwrap();
    alice.write(group, "idea.md", &idea);
    let by = alice.device("agent");
    alice.sign(group, &by).unwrap();
    meet(group, &mut alice, &mut bob);
    assert_eq!(bob.text(group, "idea.md"), Some(idea));
    println!("a personal draft is private until it is published");

    // Roles hold on every computer, whatever the sender's folder says.
    vera.pull(group, &alice, false).unwrap();
    vera.scan(group);
    vera.write(group, "plan.md", "vera's plan\n");
    vera.write(group, "vera.md", "hello\n");
    let by = vera.device("agent");
    assert!(
        vera.sign(group, &by).is_err(),
        "a viewer's agent cannot sign"
    );
    let before = bob.text(group, "plan.md");
    bob.pull(group, &vera, false).unwrap();
    assert_eq!(
        (bob.text(group, "plan.md"), bob.text(group, "vera.md")),
        (before, None)
    );
    assert!(
        bob.change(group, role(&eve.person, Role::Editor)).is_err(),
        "an editor invites no one"
    );
    let agent = alice.device("agent");
    let invite = alice
        .spaces
        .apply_rule(&group, now(), role(&eve.person, Role::Editor), &agent);
    assert!(invite.is_err(), "an admin's agent changes no access");
    // Unsigned work does not pass where signatures are required, even an editor's.
    bob.write(group, "unsigned.md", "who wrote this?\n");
    bob.scan(group);
    alice.pull(group, &bob, false).unwrap();
    alice.scan(group);
    assert_eq!(alice.text(group, "unsigned.md"), None);
    let by = bob.device("agent");
    bob.sign(group, &by).unwrap();
    alice.pull(group, &bob, false).unwrap();
    alice.scan(group);
    assert!(
        alice.text(group, "unsigned.md").is_some(),
        "signed later, it passes"
    );
    println!("viewers, editors and agents keep to their rights; signatures are required");

    // Bob is removed while he works apart: what he then signs is held.
    bob.agent(group, "Work on", "create 'late.md', 'after the removal'");
    alice
        .change(
            group,
            RuleOp::MemberRemove {
                key: bob.person.public_key(),
            },
        )
        .unwrap();
    assert!(
        bob.pull(group, &alice, false).is_err(),
        "he no longer connects"
    );
    alice.pull(group, &bob, false).unwrap();
    alice.scan(group);
    assert_eq!(alice.text(group, "late.md"), None);
    let held: Vec<Hash> = alice
        .spaces
        .approvals(&group)
        .unwrap()
        .held
        .iter()
        .copied()
        .collect();
    assert_eq!(held.len(), 1);
    alice
        .change(group, RuleOp::SnapshotApprove { snapshot: held[0] })
        .unwrap();
    alice.pull(group, &bob, false).unwrap();
    alice.scan(group);
    assert!(
        alice.text(group, "late.md").is_some(),
        "an admin lets it in"
    );
    println!("work of a removed member waits for an admin");

    // An open board: no signatures needed, and strangers may write there, but
    // only after its owner said so in as many words.
    let spec = CreateSpace {
        owner: IdentityId::Key(alice.person.public_key()),
        parent: None,
        nonce: [9; 16],
        created_at: now(),
    };
    let board = alice.spaces.create_space(spec, &alice.person).unwrap();
    let root = alice.folder(board, "board");
    alice.spaces.attach_folder(&board, &root).unwrap();
    alice.write(board, "welcome.md", "Write here\n");
    let by = alice.device("laptop");
    alice.sign(board, &by).unwrap();
    let everyone = |level| RuleOp::SetEveryone {
        level,
        app_caps: BTreeSet::new(),
    };
    let stranger = Actor::Peer {
        key: eve.laptop.public_key(),
        in_everyone_scope: true,
    };
    let writes = |c: &Computer| c.spaces.access(&stranger, &board).unwrap().can_write();
    assert!(!writes(&alice), "closed at first");
    alice.change(board, everyone(Level::View)).unwrap();
    eve.join(board, "board", &alice, true);
    eve.write(board, "hello.md", "from nobody in particular\n");
    eve.scan(board);
    alice.pull(board, &eve, true).unwrap();
    alice.scan(board);
    assert_eq!(
        alice.text(board, "hello.md"),
        None,
        "reading is not writing"
    );
    let _ = alice.change(board, everyone(Level::Edit));
    assert!(
        !writes(&alice),
        "strangers never write where signatures are required"
    );
    alice
        .change(board, RuleOp::SetSigningMode(SigningMode::Anonymous))
        .unwrap();
    alice.change(board, everyone(Level::Edit)).unwrap();
    assert!(writes(&alice));
    alice.pull(board, &eve, true).unwrap();
    alice.scan(board);
    assert_eq!(
        alice.text(board, "hello.md").as_deref(),
        Some("from nobody in particular\n")
    );
    let eves = eve.person.public_key();
    assert!(
        alice.authors(board).iter().all(|(who, _)| *who != eves),
        "and no author is recorded"
    );
    // Who wants to can still sign.
    alice.write(board, "signed.md", "by alice\n");
    let by = alice.device("agent");
    alice.sign(board, &by).unwrap();
    assert!(
        alice
            .authors(board)
            .contains(&(alice.person.public_key(), Some(by.public_key())))
    );
    eve.pull(board, &alice, true).unwrap();
    assert!(eve.text(board, "signed.md").is_some());
    println!("an opened board takes unsigned work of strangers; signing stays possible");
    println!("ok");
}
