//! LiteSVM tests for the prize pool. Run `anchor build` first; these load
//! target/deploy/prize_pool.so. Each token test runs against both SPL Token
//! and Token-2022.

use anchor_lang::{prelude::Pubkey, AccountDeserialize, InstructionData};
use litesvm::LiteSVM;
use litesvm_token::{get_spl_account, spl_token, CreateAssociatedTokenAccount, CreateMint, MintTo};
use prize_pool::{instruction as ix, Config, ConfigUpdate, Pool, PoolStatus, DAY, ENTRY_CUTOFF, ESCAPE_AFTER};
use solana_address::Address;
use solana_clock::Clock;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_message::Message;
use solana_signer::Signer;
use solana_transaction::Transaction;

const DEC: u8 = 6;
const FEE: u64 = 1_000 * 10u64.pow(DEC as u32);
const D: u32 = 20_000; // 2024-10-04 UTC, any round works
/// The first round. With 24h rounds opened on round D it runs D 00:00 to D+1 00:00.
const R: u64 = 1;
const SPL: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const T22: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
const SYS: &str = "11111111111111111111111111111111";
const LOADER_V3: &str = "BPFLoaderUpgradeab1e11111111111111111111111";

fn addr(s: &str) -> Address {
    s.parse().unwrap()
}
fn a(p: Pubkey) -> Address {
    Address::new_from_array(p.to_bytes())
}
fn pk(a: &Address) -> Pubkey {
    Pubkey::new_from_array(a.to_bytes())
}
fn pid() -> Address {
    a(prize_pool::ID)
}
fn pda(seeds: &[&[u8]]) -> Address {
    Address::find_program_address(seeds, &pid()).0
}
fn w(k: Address) -> AccountMeta {
    AccountMeta::new(k, false)
}
fn r(k: Address) -> AccountMeta {
    AccountMeta::new_readonly(k, false)
}
fn ws(k: Address) -> AccountMeta {
    AccountMeta::new(k, true)
}
fn rs(k: Address) -> AccountMeta {
    AccountMeta::new_readonly(k, true)
}

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    settler: Keypair,
    treasury: Keypair,
    treasury_ata: Address,
    /// A token account standing in for the staking program's reward vault.
    stake_ata: Address,
    mint: Address,
    tp: Address,
    players: Vec<Keypair>,
    atas: Vec<Address>,
}

fn config_pda() -> Address {
    pda(&[b"config_v2"])
}
fn pool_pda(round: u64) -> Address {
    pda(&[b"pool", &round.to_le_bytes()])
}
fn vault_pda(round: u64) -> Address {
    pda(&[b"vault", pool_pda(round).as_ref()])
}
fn ticket_pda(round: u64, who: &Address) -> Address {
    pda(&[b"ticket", pool_pda(round).as_ref(), who.as_ref()])
}
fn entry_pda(round: u64, index: u32) -> Address {
    pda(&[b"entry", pool_pda(round).as_ref(), &index.to_le_bytes()])
}

impl Env {
    /// Program deployed with the upgradeable loader and `admin` as upgrade
    /// authority, a mint on `tp`, funded players. Config is NOT initialized.
    fn bare(tp: &str, players: usize) -> Env {
        let mut svm = LiteSVM::new();
        let so = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/deploy/prize_pool.so");
        svm.add_program_from_file(pid(), so).expect("run anchor build first");
        let admin = Keypair::new();
        set_upgrade_authority(&mut svm, &admin.pubkey());

        let settler = Keypair::new();
        let treasury = Keypair::new();
        for k in [&admin, &settler, &treasury] {
            svm.airdrop(&k.pubkey(), 10_000_000_000).unwrap();
        }
        let tp = addr(tp);
        let mint = CreateMint::new(&mut svm, &admin).decimals(DEC).token_program_id(&tp).send().unwrap();
        let treasury_ata = CreateAssociatedTokenAccount::new(&mut svm, &admin, &mint)
            .owner(&treasury.pubkey())
            .token_program_id(&tp)
            .send()
            .unwrap();
        let stakers = Keypair::new();
        let stake_ata = CreateAssociatedTokenAccount::new(&mut svm, &admin, &mint)
            .owner(&stakers.pubkey())
            .token_program_id(&tp)
            .send()
            .unwrap();
        let mut env = Env { svm, admin, settler, treasury, treasury_ata, stake_ata, mint, tp, players: vec![], atas: vec![] };
        for _ in 0..players {
            env.add_player(FEE * 10);
        }
        env.at(D, 3_600);
        env
    }

    fn new(tp: &str, players: usize) -> Env {
        let mut env = Env::bare(tp, players);
        let admin = env.admin.insecure_clone();
        env.send(&[env.init_ix(&admin.pubkey())], &[&admin]).unwrap();
        env
    }

    fn add_player(&mut self, tokens: u64) -> usize {
        let p = Keypair::new();
        self.svm.airdrop(&p.pubkey(), 10_000_000_000).unwrap();
        let ata = CreateAssociatedTokenAccount::new(&mut self.svm, &self.admin, &self.mint)
            .owner(&p.pubkey())
            .token_program_id(&self.tp)
            .send()
            .unwrap();
        MintTo::new(&mut self.svm, &self.admin, &self.mint, &ata, tokens)
            .token_program_id(&self.tp)
            .send()
            .unwrap();
        self.players.push(p);
        self.atas.push(ata);
        self.players.len() - 1
    }

    /// Sets the clock to `secs` seconds into UTC day `day`.
    fn at(&mut self, day: u32, secs: i64) {
        let mut c: Clock = self.svm.get_sysvar();
        c.unix_timestamp = day as i64 * DAY + secs;
        self.svm.set_sysvar(&c);
    }

    fn send(&mut self, ixs: &[Instruction], signers: &[&Keypair]) -> Result<(), String> {
        self.svm.expire_blockhash();
        let msg = Message::new(ixs, Some(&signers[0].pubkey()));
        let tx = Transaction::new(signers, msg, self.svm.latest_blockhash());
        self.svm.send_transaction(tx).map(|_| ()).map_err(|e| format!("{:?}\n{}", e.err, e.meta.logs.join("\n")))
    }

    fn balance(&self, ata: &Address) -> u64 {
        get_spl_account::<spl_token::state::Account>(&self.svm, ata).unwrap().amount
    }
    fn supply(&self) -> u64 {
        get_spl_account::<spl_token::state::Mint>(&self.svm, &self.mint).unwrap().supply
    }
    fn pool(&self, round: u64) -> Pool {
        let acc = self.svm.get_account(&pool_pda(round)).unwrap();
        Pool::try_deserialize(&mut &acc.data[..]).unwrap()
    }
    fn config(&self) -> Config {
        let acc = self.svm.get_account(&config_pda()).unwrap();
        Config::try_deserialize(&mut &acc.data[..]).unwrap()
    }

    fn init_ix(&self, signer: &Address) -> Instruction {
        let programdata = Address::find_program_address(&[pid().as_ref()], &addr(LOADER_V3)).0;
        Instruction {
            program_id: pid(),
            accounts: vec![
                ws(*signer),
                w(config_pda()),
                r(self.mint),
                r(self.tp),
                r(pid()),
                r(programdata),
                r(addr(SYS)),
            ],
            data: ix::InitializeConfig { settler: pk(&self.settler.pubkey()), entry_fee: FEE, treasury: pk(&self.treasury.pubkey()), pool_length: DAY }.data(),
        }
    }

    fn open_ix(&self, payer: &Address, round: u64) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![ws(*payer), w(config_pda()), w(pool_pda(round)), w(vault_pda(round)), r(self.mint), r(self.tp), r(addr(SYS))],
            data: ix::OpenPool { round }.data(),
        }
    }

    fn enter_ix(&self, p: usize, round: u64, index: u32) -> Instruction {
        let who = self.players[p].pubkey();
        Instruction {
            program_id: pid(),
            accounts: vec![
                ws(who),
                r(config_pda()),
                w(pool_pda(round)),
                w(vault_pda(round)),
                r(self.mint),
                w(self.atas[p]),
                w(ticket_pda(round, &who)),
                w(entry_pda(round, index)),
                r(self.tp),
                r(addr(SYS)),
            ],
            data: ix::Enter { round, index }.data(),
        }
    }

    /// `winners` are (entry index, token account to pay) in rank order. The
    /// staking account is the pool's snapshot, or none (the program id) when unset.
    fn settle_ix(&self, signer: &Address, round: u64, winners: &[(u32, Address)], groups: Vec<u8>) -> Instruction {
        let stake_vault = self.pool(round).stake_vault;
        let stake = if stake_vault == Pubkey::default() { r(pid()) } else { w(a(stake_vault)) };
        let mut accounts = vec![
            rs(*signer),
            w(config_pda()),
            w(pool_pda(round)),
            w(vault_pda(round)),
            w(self.mint),
            w(self.treasury_ata),
            r(self.tp),
            stake,
        ];
        for (i, dest) in winners {
            accounts.push(r(entry_pda(round, *i)));
            accounts.push(w(*dest));
        }
        Instruction { program_id: pid(), accounts, data: ix::Settle { round, groups }.data() }
    }

    fn refund_ix(&self, caller: &Address, round: u64, index: u32, owner: usize) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![
                rs(*caller),
                w(config_pda()),
                w(pool_pda(round)),
                w(entry_pda(round, index)),
                w(self.players[owner].pubkey()),
                w(self.atas[owner]),
                w(vault_pda(round)),
                r(self.mint),
                r(self.tp),
            ],
            data: ix::Refund { _round: round, _index: index }.data(),
        }
    }

    fn close_entry_ix(&self, caller: &Address, round: u64, index: u32, owner: &Address) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![rs(*caller), w(pool_pda(round)), w(entry_pda(round, index)), w(*owner)],
            data: ix::CloseEntry { _round: round, _index: index }.data(),
        }
    }

    fn close_ticket_ix(&self, caller: &Address, round: u64, owner: &Address) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![rs(*caller), w(pool_pda(round)), w(ticket_pda(round, owner)), w(*owner)],
            data: ix::CloseTicket { _round: round }.data(),
        }
    }

    fn close_vault_ix(&self, caller: &Address, round: u64, opener: &Address) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![rs(*caller), w(config_pda()), w(pool_pda(round)), w(vault_pda(round)), w(*opener), r(self.tp)],
            data: ix::CloseVault { _round: round }.data(),
        }
    }

    fn close_pool_ix(&self, caller: &Address, round: u64, opener: &Address) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![rs(*caller), w(pool_pda(round)), r(vault_pda(round)), w(*opener)],
            data: ix::ClosePool { round }.data(),
        }
    }

    fn lamports(&self, a: &Address) -> u64 {
        self.svm.get_account(a).map_or(0, |x| x.lamports)
    }

    fn update_ix(&self, signer: &Address, update: ConfigUpdate) -> Instruction {
        Instruction { program_id: pid(), accounts: vec![rs(*signer), w(config_pda())], data: ix::UpdateConfig { update }.data() }
    }

    /// `stake_token` None unsets the staking vault.
    fn stake_vault_ix(&self, signer: &Address, stake_token: Option<Address>) -> Instruction {
        let acc = stake_token.map(r).unwrap_or_else(|| r(pid()));
        Instruction { program_id: pid(), accounts: vec![rs(*signer), w(config_pda()), acc], data: ix::SetStakeVault {}.data() }
    }

    /// Admin points new pools at `vault` (Pubkey::default() unsets it).
    fn set_stake_vault(&mut self, vault: Pubkey) {
        let admin = self.admin.insecure_clone();
        let token = (vault != Pubkey::default()).then(|| a(vault));
        self.send(&[self.stake_vault_ix(&admin.pubkey(), token)], &[&admin]).unwrap();
    }

    fn open(&mut self, round: u64) {
        let admin = self.admin.insecure_clone();
        self.send(&[self.open_ix(&admin.pubkey(), round)], &[&admin]).unwrap();
    }

    /// Enters each player in `who` once, in order. Returns their entry indexes.
    fn enter_all(&mut self, round: u64, who: &[usize]) -> Vec<u32> {
        who.iter()
            .map(|&p| {
                let index = self.pool(round).entries;
                let k = self.players[p].insecure_clone();
                self.send(&[self.enter_ix(p, round, index)], &[&k]).unwrap();
                index
            })
            .collect()
    }

    fn settle(&mut self, round: u64, winners: &[(u32, Address)], groups: Vec<u8>) -> Result<(), String> {
        let s = self.settler.insecure_clone();
        self.send(&[self.settle_ix(&s.pubkey(), round, winners, groups)], &[&s])
    }
}

/// Writes `authority` into the ProgramData header LiteSVM created with no
/// authority. Layout: u32 tag (3), u64 slot, Option<Pubkey>.
fn set_upgrade_authority(svm: &mut LiteSVM, authority: &Address) {
    let programdata = Address::find_program_address(&[pid().as_ref()], &addr(LOADER_V3)).0;
    let mut acc = svm.get_account(&programdata).unwrap();
    assert_eq!(&acc.data[..4], &3u32.to_le_bytes());
    acc.data[12] = 1;
    acc.data[13..45].copy_from_slice(authority.as_ref());
    svm.set_account(programdata, acc).unwrap();
}

fn expect_err(res: Result<(), String>, code: &str) {
    let err = res.expect_err(&format!("expected {code}, but the transaction succeeded"));
    assert!(err.contains(code), "expected {code}, got:\n{err}");
}

const BOTH: [&str; 2] = [SPL, T22];

/* ───────────────────────── Initialization ───────────────────────── */

#[test]
fn only_the_upgrade_authority_can_initialize() {
    let mut env = Env::bare(SPL, 1);
    let stranger = env.players[0].insecure_clone();
    expect_err(env.send(&[env.init_ix(&stranger.pubkey())], &[&stranger]), "Unauthorized");
    let admin = env.admin.insecure_clone();
    env.send(&[env.init_ix(&admin.pubkey())], &[&admin]).unwrap();
    let c = env.config();
    assert_eq!(c.admin, pk(&admin.pubkey()));
    assert_eq!(c.entry_fee, FEE);
    assert_eq!(c.treasury, pk(&env.treasury.pubkey()));
    // Cannot initialize twice.
    assert!(env.send(&[env.init_ix(&admin.pubkey())], &[&admin]).is_err());
}

/* ───────────────────────── Happy path ───────────────────────── */

#[test]
fn without_a_staking_vault_settle_burns_9_percent() {
    for tp in BOTH {
        let mut env = Env::new(tp, 4);
        env.open(R);
        // Player 0 enters twice: 5 entries, 4 wallets.
        let idx = env.enter_all(R, &[0, 1, 0, 2, 3]);
        assert_eq!((env.pool(R).entries, env.pool(R).wallets), (5, 4));
        let total = 5 * FEE;
        assert_eq!(env.balance(&vault_pda(R)), total);

        env.at(D + 1, 0);
        let before: Vec<u64> = env.atas.iter().map(|x| env.balance(x)).collect();
        let supply = env.supply();
        // 1st: player 3, 2nd: player 0's second entry, 3rd: player 2.
        let winners = [(idx[4], env.atas[3]), (idx[2], env.atas[0]), (idx[3], env.atas[2])];
        env.settle(R, &winners, vec![1, 1, 1]).unwrap();

        assert_eq!(env.balance(&env.atas[3]) - before[3], total * 35 / 100, "{tp}");
        assert_eq!(env.balance(&env.atas[0]) - before[0], total * 30 / 100);
        assert_eq!(env.balance(&env.atas[2]) - before[2], total * 25 / 100);
        assert_eq!(env.balance(&env.atas[1]), before[1]);
        assert_eq!(supply - env.supply(), total * 9 / 100, "9% burned from supply");
        assert_eq!(env.balance(&env.treasury_ata), total / 100);
        assert_eq!(env.balance(&vault_pda(R)), 0);
        assert_eq!(env.balance(&env.stake_ata), 0);
        assert_eq!(env.pool(R).status, PoolStatus::Settled);
        assert_eq!(env.config().open_pools, 0);
    }
}

#[test]
fn with_a_staking_vault_settle_burns_4_and_sends_5_to_stakers() {
    for tp in BOTH {
        let mut env = Env::new(tp, 4);
        let stake = pk(&env.stake_ata);
        env.set_stake_vault(stake);
        env.open(R);
        assert_eq!(env.pool(R).stake_vault, stake);
        let idx = env.enter_all(R, &[0, 1, 2, 3]);
        let total = 4 * FEE;

        env.at(D + 1, 0);
        let before: Vec<u64> = env.atas.iter().map(|x| env.balance(x)).collect();
        let supply = env.supply();
        let winners = [(idx[2], env.atas[2]), (idx[0], env.atas[0]), (idx[3], env.atas[3])];
        env.settle(R, &winners, vec![1, 1, 1]).unwrap();

        assert_eq!(env.balance(&env.atas[2]) - before[2], total * 35 / 100, "{tp}");
        assert_eq!(env.balance(&env.atas[0]) - before[0], total * 30 / 100);
        assert_eq!(env.balance(&env.atas[3]) - before[3], total * 25 / 100);
        assert_eq!(supply - env.supply(), total * 4 / 100, "4% burned");
        assert_eq!(env.balance(&env.stake_ata), total * 5 / 100, "5% to stakers");
        assert_eq!(env.balance(&env.treasury_ata), total / 100);
        assert_eq!(env.balance(&vault_pda(R)), 0);
    }
}

#[test]
fn rounding_dust_with_staking_still_goes_to_treasury() {
    let mut env = Env::new(SPL, 3);
    env.set_stake_vault(pk(&env.stake_ata));
    let admin = env.admin.insecure_clone();
    env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { entry_fee: Some(7), ..Default::default() })], &[&admin]).unwrap();
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    // total 21: three tied for 1st share 18; burn 4% = 0; stake 5% = 1; treasury 2.
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    let supply = env.supply();
    env.settle(R, &winners, vec![3]).unwrap();
    assert_eq!(supply - env.supply(), 0);
    assert_eq!(env.balance(&env.stake_ata), 1);
    assert_eq!(env.balance(&env.treasury_ata), 2);
    assert_eq!(env.balance(&vault_pda(R)), 0);
}

#[test]
fn each_pool_keeps_the_staking_vault_it_opened_with() {
    let mut env = Env::new(SPL, 3);
    env.open(R);
    // Set after round 1 opened: round 1 still burns 9%.
    env.set_stake_vault(pk(&env.stake_ata));
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    let supply = env.supply();
    env.settle(R, &winners, vec![1, 1, 1]).unwrap();
    assert_eq!(supply - env.supply(), 3 * FEE * 9 / 100);
    assert_eq!(env.balance(&env.stake_ata), 0);

    // Round 2 opened with it set: 5% to stakers. Unsetting it now changes nothing for round 2.
    env.open(R + 1);
    env.set_stake_vault(Pubkey::default());
    let idx = env.enter_all(R + 1, &[0, 1, 2]);
    env.at(D + 2, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    env.settle(R + 1, &winners, vec![1, 1, 1]).unwrap();
    assert_eq!(env.balance(&env.stake_ata), 3 * FEE * 5 / 100);

    // Round 3 opened after the unset: back to burning 9%.
    env.open(R + 2);
    assert_eq!(env.pool(R + 2).stake_vault, Pubkey::default());
}

#[test]
fn settle_refuses_a_missing_or_wrong_staking_account() {
    let mut env = Env::new(SPL, 4);
    env.set_stake_vault(pk(&env.stake_ata));
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let good = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    let s = env.settler.insecure_clone();
    let with_stake = |env: &Env, acc: AccountMeta| {
        let mut ix = env.settle_ix(&s.pubkey(), R, &good, vec![1, 1, 1]);
        ix.accounts[7] = acc;
        ix
    };

    // Left out (none), when the pool has a staking vault.
    expect_err(env.send(&[with_stake(&env, r(pid()))], &[&s]), "WrongStakeVault");
    // Some other token account of the right mint, such as a player's.
    expect_err(env.send(&[with_stake(&env, w(env.atas[3]))], &[&s]), "WrongStakeVault");
    // The pool's own vault: Anchor refuses the duplicate before our own check runs.
    expect_err(env.send(&[with_stake(&env, w(vault_pda(R)))], &[&s]), "ConstraintDuplicateMutableAccount");
    assert_eq!(env.pool(R).status, PoolStatus::Open);

    env.settle(R, &good, vec![1, 1, 1]).unwrap();
}

#[test]
fn a_pool_without_a_staking_vault_refuses_a_staking_account() {
    let mut env = Env::new(SPL, 3);
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let good = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    let s = env.settler.insecure_clone();
    let mut ix = env.settle_ix(&s.pubkey(), R, &good, vec![1, 1, 1]);
    ix.accounts[7] = w(env.stake_ata);
    expect_err(env.send(&[ix], &[&s]), "WrongStakeVault");
}

#[test]
fn the_staking_vault_must_be_a_token_account_of_the_play_token() {
    let mut env = Env::new(SPL, 1);
    let admin = env.admin.insecure_clone();
    // A wallet, not a token account.
    let wallet = env.players[0].pubkey();
    assert!(env.send(&[env.stake_vault_ix(&admin.pubkey(), Some(wallet))], &[&admin]).is_err());
    // A token account of some other mint.
    let other = CreateMint::new(&mut env.svm, &admin).decimals(DEC).token_program_id(&env.tp).send().unwrap();
    let other_ata = CreateAssociatedTokenAccount::new(&mut env.svm, &admin, &other).owner(&wallet).token_program_id(&env.tp).send().unwrap();
    expect_err(env.send(&[env.stake_vault_ix(&admin.pubkey(), Some(other_ata))], &[&admin]), "WrongStakeVault");
    assert_eq!(env.config().stake_vault, Pubkey::default());

    env.set_stake_vault(pk(&env.stake_ata));
    assert_eq!(env.config().stake_vault, pk(&env.stake_ata));
    env.set_stake_vault(Pubkey::default());
    assert_eq!(env.config().stake_vault, Pubkey::default());
}

#[test]
fn switching_the_mint_clears_the_staking_vault() {
    let mut env = Env::new(SPL, 1);
    env.set_stake_vault(pk(&env.stake_ata));
    let admin = env.admin.insecure_clone();
    let other = CreateMint::new(&mut env.svm, &admin).decimals(DEC).token_program_id(&env.tp).send().unwrap();
    let ix = Instruction { program_id: pid(), accounts: vec![rs(admin.pubkey()), w(config_pda()), r(other), r(env.tp)], data: ix::SetMint {}.data() };
    env.send(&[ix], &[&admin]).unwrap();
    assert_eq!(env.config().stake_vault, Pubkey::default());
}

#[test]
fn refunds_pay_nothing_to_stakers() {
    let mut env = Env::new(SPL, 2);
    env.set_stake_vault(pk(&env.stake_ata));
    env.open(R);
    let idx = env.enter_all(R, &[0, 1]);
    env.at(D + 1, 0);
    let caller = env.admin.insecure_clone();
    for (p, &i) in idx.iter().enumerate() {
        env.send(&[env.refund_ix(&caller.pubkey(), R, i, p)], &[&caller]).unwrap();
    }
    assert_eq!(env.balance(&env.atas[0]), FEE * 10);
    assert_eq!(env.balance(&env.stake_ata), 0);
}

#[test]
fn rounding_dust_goes_to_treasury() {
    let mut env = Env::new(SPL, 3);
    let admin = env.admin.insecure_clone();
    env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { entry_fee: Some(7), ..Default::default() })], &[&admin]).unwrap();
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    // total 21: three tied for 1st share 90% = 18.9 -> 6 each (18); burn 1; treasury 2.
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    let supply = env.supply();
    env.settle(R, &winners, vec![3]).unwrap();
    assert_eq!(supply - env.supply(), 1);
    assert_eq!(env.balance(&env.treasury_ata), 21 - 18 - 1);
    assert_eq!(env.balance(&vault_pda(R)), 0);
}

/* ───────────────────────── Ties ───────────────────────── */

#[test]
fn tie_shares_follow_the_places_they_cover() {
    let t = 1_000_000u64;
    let pct = |b: u64| t * b / 10_000;
    let cases: &[(&[u8], &[u64])] = &[
        (&[1, 1, 1], &[pct(3500), pct(3000), pct(2500)]),
        (&[2, 1], &[(pct(3500) + pct(3000)) / 2, (pct(3500) + pct(3000)) / 2, pct(2500)]),
        (&[1, 2], &[pct(3500), (pct(3000) + pct(2500)) / 2, (pct(3000) + pct(2500)) / 2]),
        (&[1, 1, 2], &[pct(3500), pct(3000), pct(2500) / 2, pct(2500) / 2]),
        (&[1, 3], &[pct(3500), (pct(3000) + pct(2500)) / 3, (pct(3000) + pct(2500)) / 3, (pct(3000) + pct(2500)) / 3]),
        (&[4], &[pct(9000) / 4; 4]),
    ];
    for (groups, want) in cases {
        assert_eq!(prize_pool::winner_amounts(t, groups).unwrap(), want.to_vec(), "groups {groups:?}");
        assert!(want.iter().sum::<u64>() <= pct(9000));
    }
}

#[test]
fn bad_tie_groups_are_rejected() {
    for groups in [vec![], vec![1, 1], vec![2], vec![1, 1, 1, 1], vec![0, 3], vec![3, 1]] {
        assert!(prize_pool::winner_amounts(1_000, &groups).is_err(), "{groups:?} should be rejected");
    }
}

#[test]
fn settle_pays_a_tie_on_chain() {
    let mut env = Env::new(T22, 3);
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let before: Vec<u64> = env.atas.iter().map(|x| env.balance(x)).collect();
    let winners = [(idx[1], env.atas[1]), (idx[0], env.atas[0]), (idx[2], env.atas[2])];
    env.settle(R, &winners, vec![2, 1]).unwrap();
    let total = 3 * FEE;
    assert_eq!(env.balance(&env.atas[1]) - before[1], total * 65 / 200);
    assert_eq!(env.balance(&env.atas[0]) - before[0], total * 65 / 200);
    assert_eq!(env.balance(&env.atas[2]) - before[2], total * 25 / 100);
}

/* ───────────────────────── Settle guards ───────────────────────── */

#[test]
fn settle_guards() {
    let mut env = Env::new(SPL, 4);
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    let good = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];

    // Before the pool closes.
    env.at(D, DAY - 1);
    expect_err(env.settle(R, &good, vec![1, 1, 1]), "PoolStillRunning");
    env.at(D + 1, 0);

    // Wrong signer.
    let stranger = env.players[3].insecure_clone();
    expect_err(env.send(&[env.settle_ix(&stranger.pubkey(), R, &good, vec![1, 1, 1])], &[&stranger]), "Unauthorized");

    // Paying a winner's prize to someone else's token account.
    let stolen = [(idx[0], env.atas[3]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    expect_err(env.settle(R, &stolen, vec![1, 1, 1]), "BadWinners");

    // The same entry twice.
    let dup = [(idx[0], env.atas[0]), (idx[0], env.atas[0]), (idx[2], env.atas[2])];
    expect_err(env.settle(R, &dup, vec![1, 1, 1]), "DuplicateWinner");

    // Groups that don't match the winner list.
    expect_err(env.settle(R, &good, vec![1, 1]), "BadGroups");
    expect_err(env.settle(R, &good[..2], vec![1, 1, 1]), "BadWinners");

    // An entry from another day's pool cannot win this one.
    env.at(D + 1, 60);
    env.open(R + 1);
    let other = env.enter_all(R + 1, &[3])[0];
    let mut ix = env.settle_ix(&env.settler.pubkey(), R, &good, vec![1, 1, 1]);
    ix.accounts[8] = r(entry_pda(R + 1, other));
    ix.accounts[9] = w(env.atas[3]);
    let s = env.settler.insecure_clone();
    expect_err(env.send(&[ix], &[&s]), "BadWinners");

    // Works once, and only once.
    env.settle(R, &good, vec![1, 1, 1]).unwrap();
    expect_err(env.settle(R, &good, vec![1, 1, 1]), "NotOpen");
}

/* ───────────────────────── Entering ───────────────────────── */

#[test]
fn entry_index_must_be_the_next_one() {
    let mut env = Env::new(SPL, 1);
    env.open(R);
    let k = env.players[0].insecure_clone();
    expect_err(env.send(&[env.enter_ix(0, R, 5)], &[&k]), "StaleIndex");
}

#[test]
fn a_player_without_enough_tokens_cannot_enter() {
    let mut env = Env::new(SPL, 0);
    let p = env.add_player(FEE - 1);
    env.open(R);
    let k = env.players[p].insecure_clone();
    assert!(env.send(&[env.enter_ix(p, R, 0)], &[&k]).is_err());
    assert_eq!(env.pool(R).entries, 0);
}

#[test]
fn paused_blocks_new_entries() {
    let mut env = Env::new(SPL, 1);
    env.open(R);
    let admin = env.admin.insecure_clone();
    env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { paused: Some(true), ..Default::default() })], &[&admin]).unwrap();
    let k = env.players[0].insecure_clone();
    expect_err(env.send(&[env.enter_ix(0, R, 0)], &[&k]), "Paused");
}

/* ───────────────────────── Refunds ───────────────────────── */

#[test]
fn fewer_than_three_wallets_refunds_everyone_in_full() {
    for tp in BOTH {
        let mut env = Env::new(tp, 2);
        let start: Vec<u64> = env.atas.iter().map(|x| env.balance(x)).collect();
        env.open(R);
        // Three entries but only two wallets.
        let idx = env.enter_all(R, &[0, 1, 0]);
        let anyone = env.players[1].insecure_clone();

        expect_err(env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]), "PoolStillRunning");
        env.at(D + 1, 0);
        let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[0])];
        expect_err(env.settle(R, &winners, vec![1, 1, 1]), "NotEnoughWallets");

        let supply = env.supply();
        for (i, owner) in [(idx[0], 0), (idx[1], 1), (idx[2], 0)] {
            env.send(&[env.refund_ix(&anyone.pubkey(), R, i, owner)], &[&anyone]).unwrap();
            assert!(env.svm.get_account(&entry_pda(R, i)).map_or(true, |a| a.lamports == 0), "entry closed");
        }
        assert_eq!(env.atas.iter().map(|x| env.balance(x)).collect::<Vec<_>>(), start, "{tp}");
        assert_eq!(env.supply(), supply, "nothing burned");
        assert_eq!(env.balance(&env.treasury_ata), 0);
        assert_eq!(env.pool(R).status, PoolStatus::Refunded);
        assert_eq!(env.config().open_pools, 0);

        // A refunded entry cannot be refunded again.
        assert!(env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]).is_err());
    }
}

#[test]
fn refund_must_go_to_the_entry_owner() {
    let mut env = Env::new(SPL, 3);
    env.open(R);
    let idx = env.enter_all(R, &[0, 1]);
    env.at(D + 1, 0);
    let thief = env.players[2].insecure_clone();
    // Entry 0 belongs to player 0; try to send its refund to player 2.
    expect_err(env.send(&[env.refund_ix(&thief.pubkey(), R, idx[0], 2)], &[&thief]), "BadWinners");
}

#[test]
fn an_unsettled_pool_can_be_refunded_after_seven_days() {
    let mut env = Env::new(SPL, 3);
    let start: Vec<u64> = env.atas.iter().map(|x| env.balance(x)).collect();
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    let anyone = env.players[0].insecure_clone();

    env.at(D + 1, 0);
    expect_err(env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]), "NotRefundable");
    env.at(D + 1, ESCAPE_AFTER - 1);
    expect_err(env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]), "NotRefundable");

    env.at(D + 1, ESCAPE_AFTER);
    env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]).unwrap();
    // Once refunding has started the settler can no longer settle.
    let winners = [(idx[1], env.atas[1]), (idx[2], env.atas[2]), (idx[0], env.atas[0])];
    assert!(env.settle(R, &winners, vec![1, 1, 1]).is_err());
    for (i, owner) in [(idx[1], 1), (idx[2], 2)] {
        env.send(&[env.refund_ix(&anyone.pubkey(), R, i, owner)], &[&anyone]).unwrap();
    }
    assert_eq!(env.atas.iter().map(|x| env.balance(x)).collect::<Vec<_>>(), start);
    assert_eq!(env.pool(R).status, PoolStatus::Refunded);
}

#[test]
fn a_settled_pool_cannot_be_refunded() {
    let mut env = Env::new(SPL, 3);
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    env.settle(R, &winners, vec![1, 1, 1]).unwrap();
    env.at(D + 1, ESCAPE_AFTER);
    let anyone = env.players[0].insecure_clone();
    expect_err(env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]), "NotRefundable");
}

/* ───────────────────────── Admin ───────────────────────── */

#[test]
fn a_fee_change_applies_to_the_next_pool_only() {
    let mut env = Env::new(SPL, 1);
    env.open(R);
    let admin = env.admin.insecure_clone();
    env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { entry_fee: Some(2 * FEE), ..Default::default() })], &[&admin]).unwrap();
    let before = env.balance(&env.atas[0]);
    env.enter_all(R, &[0]);
    assert_eq!(before - env.balance(&env.atas[0]), FEE, "today's pool keeps its fee");

    env.at(D + 1, 60);
    env.open(R + 1);
    assert_eq!(env.pool(R + 1).entry_fee, 2 * FEE);
}

#[test]
fn only_the_admin_can_update_config() {
    let mut env = Env::new(SPL, 1);
    let stranger = env.players[0].insecure_clone();
    let update = ConfigUpdate { treasury: Some(pk(&stranger.pubkey())), ..Default::default() };
    expect_err(env.send(&[env.update_ix(&stranger.pubkey(), update)], &[&stranger]), "Unauthorized");
    assert_eq!(env.config().treasury, pk(&env.treasury.pubkey()));
    expect_err(env.send(&[env.stake_vault_ix(&stranger.pubkey(), Some(env.atas[0]))], &[&stranger]), "Unauthorized");
    assert_eq!(env.config().stake_vault, Pubkey::default());
}

#[test]
fn the_mint_cannot_change_while_a_pool_is_open() {
    let mut env = Env::new(SPL, 3);
    let admin = env.admin.insecure_clone();
    let other = CreateMint::new(&mut env.svm, &admin).decimals(DEC).token_program_id(&env.tp).send().unwrap();
    let set_mint = |env: &Env| Instruction {
        program_id: pid(),
        accounts: vec![rs(admin.pubkey()), w(config_pda()), r(other), r(env.tp)],
        data: ix::SetMint {}.data(),
    };
    env.open(R);
    expect_err(env.send(&[set_mint(&env)], &[&admin]), "PoolsStillOpen");

    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    env.settle(R, &winners, vec![1, 1, 1]).unwrap();
    env.send(&[set_mint(&env)], &[&admin]).unwrap();
    assert_eq!(env.config().mint, pk(&other));
}

/* ───────────────────────── Rounds ───────────────────────── */

#[test]
fn entries_close_ten_minutes_before_a_round_ends() {
    assert_eq!(ENTRY_CUTOFF, 600);
    let mut env = Env::new(SPL, 2);
    env.open(R);
    let cutoff = DAY - 600; // 23:50 UTC for a 24h round
    assert_eq!(env.pool(R).entries_close_at, D as i64 * DAY + cutoff);
    env.at(D, cutoff - 1);
    env.enter_all(R, &[0]);
    env.at(D, cutoff);
    let k = env.players[1].insecure_clone();
    expect_err(env.send(&[env.enter_ix(1, R, 1)], &[&k]), "EntriesClosed");
}

#[test]
fn rounds_open_in_order_and_never_overlap() {
    let mut env = Env::new(SPL, 1);
    let admin = env.admin.insecure_clone();
    expect_err(env.send(&[env.open_ix(&admin.pubkey(), R + 1)], &[&admin]), "WrongRound");
    env.open(R);
    // Round 2 can't open while round 1 is still running.
    env.at(D, DAY - 1);
    expect_err(env.send(&[env.open_ix(&admin.pubkey(), R + 1)], &[&admin]), "PreviousPoolOpen");
    // Once round 1 closes, round 2 opens, aligned to the next day.
    env.at(D + 1, 120);
    env.send(&[env.open_ix(&admin.pubkey(), R + 1)], &[&admin]).unwrap();
    let p = env.pool(R + 1);
    assert_eq!((p.round, p.start, p.closes_at), (R + 1, (D + 1) as i64 * DAY, (D + 2) as i64 * DAY));
    assert_eq!(env.config().last_round, R + 1);
}

#[test]
fn a_round_cannot_open_inside_its_own_entry_cutoff() {
    let mut env = Env::new(SPL, 1);
    let admin = env.admin.insecure_clone();
    env.at(D, DAY - 600);
    expect_err(env.send(&[env.open_ix(&admin.pubkey(), R)], &[&admin]), "EntriesClosed");
}

#[test]
fn every_round_length_closes_entries_ten_minutes_before_the_end() {
    for length in [3_600, 3 * 3_600, 6 * 3_600, 12 * 3_600, DAY] {
        let mut env = Env::new(SPL, 1);
        let admin = env.admin.insecure_clone();
        env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { pool_length: Some(length), ..Default::default() })], &[&admin]).unwrap();
        env.at(D, 30);
        env.open(R);
        let p = env.pool(R);
        assert_eq!(p.closes_at, D as i64 * DAY + length, "{length}s round");
        assert_eq!(p.entries_close_at, p.closes_at - 600, "{length}s round");
        // Entries are still open 11 minutes before the end.
        env.at(D, length - 660);
        env.enter_all(R, &[0]);
    }
}

#[test]
fn a_length_change_applies_from_the_next_round() {
    let mut env = Env::new(SPL, 1);
    env.open(R);
    let admin = env.admin.insecure_clone();
    env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { pool_length: Some(3_600), ..Default::default() })], &[&admin]).unwrap();
    assert_eq!(env.pool(R).length, DAY, "the open round keeps its length");
    assert_eq!(env.pool(R).closes_at, (D + 1) as i64 * DAY);

    // Next round: one hour, aligned to the hour, entries close 10 minutes early.
    env.at(D + 1, 3 * 3_600 + 125);
    env.open(R + 1);
    let p = env.pool(R + 1);
    assert_eq!(p.length, 3_600);
    assert_eq!(p.start, (D + 1) as i64 * DAY + 3 * 3_600);
    assert_eq!(p.closes_at, p.start + 3_600);
    assert_eq!(p.entries_close_at, p.closes_at - 600);
}

#[test]
fn only_preset_round_lengths_are_allowed() {
    let mut env = Env::new(SPL, 0);
    let admin = env.admin.insecure_clone();
    for bad in [0, 60, 1_800, 7_200, 2 * DAY] {
        expect_err(env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { pool_length: Some(bad), ..Default::default() })], &[&admin]), "BadPoolLength");
    }
    for good in [3_600, 3 * 3_600, 6 * 3_600, 12 * 3_600, DAY] {
        env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { pool_length: Some(good), ..Default::default() })], &[&admin]).unwrap();
        assert_eq!(env.config().pool_length, good);
    }
}

/* ───────────────────────── Admin handover ───────────────────────── */

#[test]
fn admin_handover_needs_the_new_admin_to_accept() {
    let mut env = Env::new(SPL, 2);
    let admin = env.admin.insecure_clone();
    let next = env.players[0].insecure_clone();
    let stranger = env.players[1].insecure_clone();
    let accept = |who: &Keypair| Instruction {
        program_id: pid(),
        accounts: vec![rs(who.pubkey()), w(config_pda())],
        data: ix::AcceptAdmin {}.data(),
    };

    env.send(&[env.update_ix(&admin.pubkey(), ConfigUpdate { new_admin: Some(pk(&next.pubkey())), ..Default::default() })], &[&admin]).unwrap();
    assert_eq!(env.config().admin, pk(&admin.pubkey()), "proposing does not hand over yet");
    assert_eq!(env.config().pending_admin, Some(pk(&next.pubkey())));

    expect_err(env.send(&[accept(&stranger)], &[&stranger]), "NotPendingAdmin");
    env.send(&[accept(&next)], &[&next]).unwrap();
    let c = env.config();
    assert_eq!(c.admin, pk(&next.pubkey()));
    assert_eq!(c.pending_admin, None);

    // The old admin is out; the new one is in.
    let pause = ConfigUpdate { paused: Some(true), ..Default::default() };
    expect_err(env.send(&[env.update_ix(&admin.pubkey(), pause.clone())], &[&admin]), "Unauthorized");
    env.send(&[env.update_ix(&next.pubkey(), pause)], &[&next]).unwrap();
    assert!(env.config().paused);
}


/* ───────────────────────── Closing accounts ───────────────────────── */

#[test]
fn an_empty_round_is_closed_so_it_never_blocks_a_token_switch() {
    for tp in BOTH {
        let mut env = Env::new(tp, 3);
        let admin = env.admin.insecure_clone();
        // A stranger opens the round and nobody enters.
        let opener = env.players[0].insecure_clone();
        env.send(&[env.open_ix(&opener.pubkey(), R)], &[&opener]).unwrap();
        assert_eq!(env.pool(R).opener, pk(&opener.pubkey()), "{tp}");
        assert_eq!(env.config().open_pools, 1);
        let anyone = env.players[1].insecure_clone();

        expect_err(env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener.pubkey())], &[&anyone]), "NotFinal");
        env.at(D + 1, 0);
        // The vault's rent can only go back to the opener.
        expect_err(env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &anyone.pubkey())], &[&anyone]), "WrongOpener");
        let before = env.lamports(&opener.pubkey());
        let vault_rent = env.lamports(&vault_pda(R));
        assert!(vault_rent > 0);
        env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener.pubkey())], &[&anyone]).unwrap();
        assert_eq!(env.lamports(&opener.pubkey()), before + vault_rent, "opener gets the vault rent back");
        assert_eq!(env.lamports(&vault_pda(R)), 0, "vault closed");
        assert_eq!(env.pool(R).status, PoolStatus::Refunded);
        assert_eq!(env.config().open_pools, 0);
        assert!(env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener.pubkey())], &[&anyone]).is_err(), "only once");
        // Lamports sent to the closed vault's address don't keep the record open.
        let mut data = 2u32.to_le_bytes().to_vec(); // System Program: Transfer
        data.extend_from_slice(&1_000_000u64.to_le_bytes());
        let gift = Instruction { program_id: addr(SYS), accounts: vec![ws(anyone.pubkey()), w(vault_pda(R))], data };
        env.send(&[gift], &[&anyone]).unwrap();
        let before = env.lamports(&opener.pubkey());
        let rent = env.lamports(&pool_pda(R));
        env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener.pubkey())], &[&anyone]).unwrap();
        assert_eq!(env.lamports(&opener.pubkey()), before + rent, "{tp}: the empty round's record goes back to its opener");

        let other = CreateMint::new(&mut env.svm, &admin).decimals(DEC).token_program_id(&env.tp).send().unwrap();
        let set_mint = Instruction { program_id: pid(), accounts: vec![rs(admin.pubkey()), w(config_pda()), r(other), r(env.tp)], data: ix::SetMint {}.data() };
        env.send(&[set_mint], &[&admin]).unwrap();
        assert_eq!(env.config().mint, pk(&other));
    }
}

#[test]
fn a_round_with_entries_cannot_be_closed_as_empty() {
    let mut env = Env::new(SPL, 3);
    env.open(R);
    env.enter_all(R, &[0]);
    env.at(D + 9, 0);
    let anyone = env.players[1].insecure_clone();
    let admin = env.admin.pubkey();
    expect_err(env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &admin)], &[&anyone]), "NotFinal");
    assert_eq!(env.config().open_pools, 1, "it still needs its refund");
}

#[test]
fn after_a_settle_every_entry_ticket_and_the_vault_give_their_rent_back() {
    for tp in BOTH {
        let mut env = Env::new(tp, 3);
        let opener = env.admin.pubkey();
        env.open(R);
        // Player 0 enters twice: two entries, one ticket.
        let idx = env.enter_all(R, &[0, 1, 2, 0]);
        let anyone = env.settler.insecure_clone();
        let p0 = env.players[0].pubkey();

        // Nothing closes while the round is still open.
        expect_err(env.send(&[env.close_entry_ix(&anyone.pubkey(), R, idx[0], &p0)], &[&anyone]), "NotFinal");
        expect_err(env.send(&[env.close_ticket_ix(&anyone.pubkey(), R, &p0)], &[&anyone]), "NotFinal");
        expect_err(env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "NotFinal");

        env.at(D + 1, 0);
        let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
        env.settle(R, &winners, vec![1, 1, 1]).unwrap();

        // The record waits for everything else.
        expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "StillInUse");

        // Rent goes only to the owner, whoever sends it.
        let p1 = env.players[1].pubkey();
        expect_err(env.send(&[env.close_entry_ix(&anyone.pubkey(), R, idx[0], &p1)], &[&anyone]), "BadWinners");
        let owners = [0usize, 1, 2, 0];
        for (k, &i) in idx.iter().enumerate() {
            let owner = env.players[owners[k]].pubkey();
            let before = env.lamports(&owner);
            let rent = env.lamports(&entry_pda(R, i));
            env.send(&[env.close_entry_ix(&anyone.pubkey(), R, i, &owner)], &[&anyone]).unwrap();
            assert_eq!(env.lamports(&owner), before + rent, "{tp}: entry {i}");
            assert_eq!(env.lamports(&entry_pda(R, i)), 0);
        }
        for p in 0..3 {
            let owner = env.players[p].pubkey();
            let before = env.lamports(&owner);
            let rent = env.lamports(&ticket_pda(R, &owner));
            assert!(rent > 0);
            env.send(&[env.close_ticket_ix(&anyone.pubkey(), R, &owner)], &[&anyone]).unwrap();
            assert_eq!(env.lamports(&owner), before + rent, "{tp}: ticket {p}");
        }
        assert_eq!((env.pool(R).refunded, env.pool(R).wallets), (4, 0), "{tp}: every entry and ticket counted closed");
        // Entries and tickets are gone, but the vault isn't.
        expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "StillInUse");
        expect_err(env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &p0)], &[&anyone]), "WrongOpener");
        let before = env.lamports(&opener);
        let rent = env.lamports(&vault_pda(R));
        env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
        assert_eq!(env.lamports(&opener), before + rent, "{tp}: vault");

        // Last, the pool record: its rent goes only to the opener.
        expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &p0)], &[&anyone]), "WrongOpener");
        let before = env.lamports(&opener);
        let rent = env.lamports(&pool_pda(R));
        assert!(rent > 0);
        env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
        assert_eq!(env.lamports(&opener), before + rent, "{tp}: pool record");
        assert_eq!(env.lamports(&pool_pda(R)), 0, "{tp}: pool record closed");
        assert!(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).is_err(), "only once");

        // The round can't be opened again; the next one opens as usual.
        let admin = env.admin.insecure_clone();
        expect_err(env.send(&[env.open_ix(&admin.pubkey(), R)], &[&admin]), "WrongRound");
        env.open(R + 1);
        assert_eq!(env.pool(R + 1).round, R + 1);
    }
}

#[test]
fn after_refunds_tickets_and_the_vault_close_too() {
    let mut env = Env::new(SPL, 2);
    let opener = env.admin.pubkey();
    env.open(R);
    let idx = env.enter_all(R, &[0, 1]);
    env.at(D + 1, 0);
    let anyone = env.players[1].insecure_clone();
    env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]).unwrap();
    // Half refunded: the vault still holds the other fee.
    expect_err(env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "NotFinal");
    env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[1], 1)], &[&anyone]).unwrap();
    for p in 0..2 {
        let owner = env.players[p].pubkey();
        env.send(&[env.close_ticket_ix(&anyone.pubkey(), R, &owner)], &[&anyone]).unwrap();
        assert_eq!(env.lamports(&ticket_pda(R, &owner)), 0);
    }
    env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
    assert_eq!(env.lamports(&vault_pda(R)), 0);
    // A refunded round's entries were already closed by the refund.
    assert!(env.send(&[env.close_entry_ix(&anyone.pubkey(), R, idx[0], &env.players[0].pubkey())], &[&anyone]).is_err());
    let before = env.lamports(&opener);
    let rent = env.lamports(&pool_pda(R));
    env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
    assert_eq!(env.lamports(&opener), before + rent, "the refunded round's record closes too");
}

#[test]
fn a_pool_record_closes_only_when_final() {
    let mut env = Env::new(SPL, 3);
    let opener = env.admin.pubkey();
    let anyone = env.players[1].insecure_clone();
    env.open(R);
    // Open, and still open after its close time while nobody settles or refunds.
    expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "NotFinal");
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "NotFinal");
    // Refunding (one of three refunded) isn't final either.
    let settler = env.settler.insecure_clone();
    env.send(&[env.refund_ix(&settler.pubkey(), R, idx[0], 0)], &[&settler]).unwrap();
    assert_eq!(env.pool(R).status, PoolStatus::Refunding);
    expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "NotFinal");
}

#[test]
fn a_ticket_left_open_keeps_the_pool_record() {
    let mut env = Env::new(SPL, 3);
    let opener = env.admin.pubkey();
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    env.settle(R, &winners, vec![1, 1, 1]).unwrap();
    let anyone = env.settler.insecure_clone();
    for p in 0..3 {
        let owner = env.players[p].pubkey();
        env.send(&[env.close_entry_ix(&anyone.pubkey(), R, idx[p], &owner)], &[&anyone]).unwrap();
    }
    for p in 0..2 {
        let owner = env.players[p].pubkey();
        env.send(&[env.close_ticket_ix(&anyone.pubkey(), R, &owner)], &[&anyone]).unwrap();
    }
    env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
    expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "StillInUse");
    let last = env.players[2].pubkey();
    env.send(&[env.close_ticket_ix(&anyone.pubkey(), R, &last)], &[&anyone]).unwrap();
    env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
}

#[test]
fn an_entry_left_open_keeps_the_pool_record() {
    let mut env = Env::new(SPL, 3);
    let opener = env.admin.pubkey();
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    env.settle(R, &winners, vec![1, 1, 1]).unwrap();
    let anyone = env.settler.insecure_clone();
    for p in 0..3 {
        let owner = env.players[p].pubkey();
        env.send(&[env.close_ticket_ix(&anyone.pubkey(), R, &owner)], &[&anyone]).unwrap();
    }
    for p in 0..2 {
        let owner = env.players[p].pubkey();
        env.send(&[env.close_entry_ix(&anyone.pubkey(), R, idx[p], &owner)], &[&anyone]).unwrap();
    }
    env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
    expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]), "StillInUse");
    let last = env.players[2].pubkey();
    env.send(&[env.close_entry_ix(&anyone.pubkey(), R, idx[2], &last)], &[&anyone]).unwrap();
    env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener)], &[&anyone]).unwrap();
}

#[test]
fn a_vault_holding_tokens_cannot_be_closed() {
    let mut env = Env::new(SPL, 3);
    let opener = env.admin.pubkey();
    let admin = env.admin.insecure_clone();
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2]);
    env.at(D + 1, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    env.settle(R, &winners, vec![1, 1, 1]).unwrap();
    // Someone sends tokens to the settled vault.
    MintTo::new(&mut env.svm, &admin, &env.mint, &vault_pda(R), 5).token_program_id(&env.tp).send().unwrap();
    expect_err(env.send(&[env.close_vault_ix(&admin.pubkey(), R, &opener)], &[&admin]), "VaultNotEmpty");
}

#[test]
fn tokens_sent_to_an_empty_rounds_vault_do_not_keep_it_open() {
    let mut env = Env::new(SPL, 3);
    let admin = env.admin.insecure_clone();
    let opener = env.players[0].insecure_clone();
    env.send(&[env.open_ix(&opener.pubkey(), R)], &[&opener]).unwrap();
    MintTo::new(&mut env.svm, &admin, &env.mint, &vault_pda(R), 1).token_program_id(&env.tp).send().unwrap();
    env.at(D + 1, 0);
    let anyone = env.players[1].insecure_clone();
    env.send(&[env.close_vault_ix(&anyone.pubkey(), R, &opener.pubkey())], &[&anyone]).unwrap();
    assert_eq!(env.pool(R).status, PoolStatus::Refunded);
    assert_eq!(env.config().open_pools, 0);
    assert_eq!(env.balance(&vault_pda(R)), 1, "the stray token stays in the vault");
    // The pool signs for that vault, so its record stays too.
    expect_err(env.send(&[env.close_pool_ix(&anyone.pubkey(), R, &opener.pubkey())], &[&anyone]), "StillInUse");
}

#[test]
fn the_settler_can_refund_a_closed_round_at_once_others_wait_seven_days() {
    for tp in BOTH {
        let mut env = Env::new(tp, 3);
        let start: Vec<u64> = env.atas.iter().map(|x| env.balance(x)).collect();
        env.open(R);
        // Three wallets, so only the escape hatch or the settler can refund.
        let idx = env.enter_all(R, &[0, 1, 2]);
        let settler = env.settler.insecure_clone();
        let anyone = env.players[0].insecure_clone();
        // Not while the round is still running, settler or not.
        expect_err(env.send(&[env.refund_ix(&settler.pubkey(), R, idx[0], 0)], &[&settler]), "PoolStillRunning");

        env.at(D + 1, 0);
        expect_err(env.send(&[env.refund_ix(&anyone.pubkey(), R, idx[0], 0)], &[&anyone]), "NotRefundable");
        for (i, owner) in [(idx[0], 0), (idx[1], 1), (idx[2], 2)] {
            env.send(&[env.refund_ix(&settler.pubkey(), R, i, owner)], &[&settler]).unwrap();
        }
        assert_eq!(env.atas.iter().map(|x| env.balance(x)).collect::<Vec<_>>(), start, "{tp}: every fee back");
        assert_eq!(env.pool(R).status, PoolStatus::Refunded);
        assert_eq!(env.config().open_pools, 0);
    }
}

#[test]
fn the_settler_cannot_refund_a_settled_round() {
    let mut env = Env::new(SPL, 3);
    env.open(R);
    let idx = env.enter_all(R, &[0, 1, 2, 0]);
    env.at(D + 1, 0);
    let winners = [(idx[0], env.atas[0]), (idx[1], env.atas[1]), (idx[2], env.atas[2])];
    env.settle(R, &winners, vec![1, 1, 1]).unwrap();
    let settler = env.settler.insecure_clone();
    expect_err(env.send(&[env.refund_ix(&settler.pubkey(), R, idx[3], 0)], &[&settler]), "NotRefundable");
}
