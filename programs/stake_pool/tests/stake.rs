//! LiteSVM tests for the staking pool. Run `anchor build` first; these load
//! target/deploy/stake_pool.so.

use anchor_lang::{prelude::Pubkey, AccountDeserialize, InstructionData};
use litesvm::LiteSVM;
use litesvm_token::{get_spl_account, spl_token, CreateAssociatedTokenAccount, CreateMint, MintTo};
use solana_address::Address;
use solana_clock::Clock;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_message::Message;
use solana_signer::Signer;
use solana_transaction::Transaction;
use stake_pool::{instruction as ix, Board, StakeConfig, Staker, DAY, DEFAULT_BOARD_SIZE, MAX_SEATS, NO_SEAT};

const SEATS: usize = DEFAULT_BOARD_SIZE as usize;

const DEC: u8 = 6;
const TOK: u64 = 10u64.pow(DEC as u32);
/// Day the program is initialized on; payouts start with this day.
const D: u64 = 20_000;
const SPL: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const T22: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
const SYS: &str = "11111111111111111111111111111111";
const LOADER_V3: &str = "BPFLoaderUpgradeab1e11111111111111111111111";
const BOTH: [&str; 2] = [SPL, T22];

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
    a(stake_pool::ID)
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

fn config_pda() -> Address {
    pda(&[b"stake_config"])
}
fn board_pda() -> Address {
    pda(&[b"board"])
}
fn stake_vault(mint: &Address) -> Address {
    pda(&[b"stake_vault", mint.as_ref()])
}
fn reward_vault(mint: &Address) -> Address {
    pda(&[b"reward_vault", mint.as_ref()])
}
fn staker_pda(owner: &Address) -> Address {
    pda(&[b"staker", owner.as_ref()])
}

struct Env {
    svm: LiteSVM,
    admin: Keypair,
    mint: Address,
    tp: Address,
    users: Vec<Keypair>,
    atas: Vec<Address>,
}

impl Env {
    fn bare(tp: &str) -> Env {
        let mut svm = LiteSVM::new();
        let so = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/deploy/stake_pool.so");
        svm.add_program_from_file(pid(), so).expect("run anchor build first");
        let admin = Keypair::new();
        set_upgrade_authority(&mut svm, &admin.pubkey());
        svm.airdrop(&admin.pubkey(), 100_000_000_000).unwrap();
        let tp = addr(tp);
        let mint = CreateMint::new(&mut svm, &admin).decimals(DEC).token_program_id(&tp).send().unwrap();
        let mut env = Env { svm, admin, mint, tp, users: vec![], atas: vec![] };
        env.at(D, 3_600);
        env
    }

    /// Initialized on day D, with `users` funded with 1,000,000 tokens each.
    fn new(tp: &str, users: usize) -> Env {
        let mut env = Env::bare(tp);
        let admin = env.admin.insecure_clone();
        env.send(&[env.init_ix(&admin.pubkey())], &[&admin]).unwrap();
        for _ in 0..users {
            env.add_user(1_000_000 * TOK);
        }
        env
    }

    fn add_user(&mut self, tokens: u64) -> usize {
        let u = Keypair::new();
        self.svm.airdrop(&u.pubkey(), 1_000_000_000).unwrap();
        let ata = CreateAssociatedTokenAccount::new(&mut self.svm, &self.admin, &self.mint)
            .owner(&u.pubkey())
            .token_program_id(&self.tp)
            .send()
            .unwrap();
        if tokens > 0 {
            MintTo::new(&mut self.svm, &self.admin, &self.mint, &ata, tokens).token_program_id(&self.tp).send().unwrap();
        }
        self.users.push(u);
        self.atas.push(ata);
        self.users.len() - 1
    }

    fn at(&mut self, day: u64, secs: i64) {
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
    fn config(&self) -> StakeConfig {
        let acc = self.svm.get_account(&config_pda()).unwrap();
        StakeConfig::try_deserialize(&mut &acc.data[..]).unwrap()
    }
    fn staker(&self, u: usize) -> Option<Staker> {
        let acc = self.svm.get_account(&staker_pda(&self.users[u].pubkey()))?;
        if acc.data.is_empty() {
            return None;
        }
        Some(Staker::try_deserialize(&mut &acc.data[..]).unwrap())
    }
    fn board(&self) -> Board {
        let acc = self.svm.get_account(&board_pda()).unwrap();
        *bytemuck::from_bytes::<Board>(&acc.data[8..8 + std::mem::size_of::<Board>()])
    }
    /// What `u` could claim right now.
    fn owed(&self, u: usize) -> u64 {
        let s = self.staker(u).unwrap();
        let seat = if s.seat == NO_SEAT { 0 } else { self.board().seats[s.seat as usize].accrued };
        s.claimable + seat
    }

    fn init_ix(&self, signer: &Address) -> Instruction {
        let programdata = Address::find_program_address(&[pid().as_ref()], &addr(LOADER_V3)).0;
        Instruction {
            program_id: pid(),
            accounts: vec![
                ws(*signer),
                w(config_pda()),
                w(board_pda()),
                w(stake_vault(&self.mint)),
                w(reward_vault(&self.mint)),
                r(self.mint),
                r(self.tp),
                r(pid()),
                r(programdata),
                r(addr(SYS)),
            ],
            data: ix::Initialize {}.data(),
        }
    }

    fn stake_ix(&self, u: usize, amount: u64) -> Instruction {
        let who = self.users[u].pubkey();
        Instruction {
            program_id: pid(),
            accounts: vec![
                ws(who),
                w(config_pda()),
                w(board_pda()),
                w(staker_pda(&who)),
                w(self.atas[u]),
                w(stake_vault(&self.mint)),
                r(self.mint),
                r(self.tp),
                r(addr(SYS)),
            ],
            data: ix::Stake { amount }.data(),
        }
    }

    fn unstake_ix(&self, u: usize, amount: u64) -> Instruction {
        let who = self.users[u].pubkey();
        Instruction {
            program_id: pid(),
            accounts: vec![
                rs(who),
                w(config_pda()),
                w(board_pda()),
                w(staker_pda(&who)),
                w(self.atas[u]),
                w(stake_vault(&self.mint)),
                r(self.mint),
                r(self.tp),
            ],
            data: ix::Unstake { amount }.data(),
        }
    }

    fn take_seat_ix(&self, caller: &Address, challenger: usize, bumped: Option<Address>) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![
                rs(*caller),
                r(config_pda()),
                w(board_pda()),
                w(staker_pda(&self.users[challenger].pubkey())),
                bumped.map(|b| w(staker_pda(&b))).unwrap_or_else(|| r(pid())),
            ],
            data: ix::TakeSeat {}.data(),
        }
    }

    fn distribute_ix(&self) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![w(config_pda()), w(board_pda()), r(reward_vault(&self.mint))],
            data: ix::Distribute {}.data(),
        }
    }

    fn claim_ix(&self, u: usize) -> Instruction {
        let who = self.users[u].pubkey();
        Instruction {
            program_id: pid(),
            accounts: vec![
                rs(who),
                w(config_pda()),
                w(board_pda()),
                w(staker_pda(&who)),
                w(self.atas[u]),
                w(reward_vault(&self.mint)),
                r(self.mint),
                r(self.tp),
            ],
            data: ix::Claim {}.data(),
        }
    }

    fn update_ix(&self, signer: &Address, paused: Option<bool>, new_admin: Option<Pubkey>) -> Instruction {
        self.settings_ix(signer, paused, new_admin, None, None)
    }
    fn settings_ix(
        &self,
        signer: &Address,
        paused: Option<bool>,
        new_admin: Option<Pubkey>,
        board_size: Option<u8>,
        payout_hour: Option<u8>,
    ) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![rs(*signer), w(config_pda())],
            data: ix::UpdateConfig { paused, new_admin, board_size, payout_hour }.data(),
        }
    }
    fn set_board_size(&mut self, n: u8) -> Result<(), String> {
        let k = self.admin.insecure_clone();
        self.send(&[self.settings_ix(&k.pubkey(), None, None, Some(n), None)], &[&k])
    }
    fn set_payout_hour(&mut self, h: u8) -> Result<(), String> {
        let k = self.admin.insecure_clone();
        self.send(&[self.settings_ix(&k.pubkey(), None, None, None, Some(h))], &[&k])
    }
    fn trim_ix(&self, caller: &Address, bumped: usize) -> Instruction {
        Instruction {
            program_id: pid(),
            accounts: vec![rs(*caller), r(config_pda()), w(board_pda()), w(staker_pda(&self.users[bumped].pubkey()))],
            data: ix::TrimSeat {}.data(),
        }
    }
    /// Anyone (here the admin) frees `bumped`'s seat from an oversize board.
    fn trim(&mut self, bumped: usize) -> Result<(), String> {
        let k = self.admin.insecure_clone();
        self.send(&[self.trim_ix(&k.pubkey(), bumped)], &[&k])
    }

    fn stake(&mut self, u: usize, amount: u64) -> Result<(), String> {
        let k = self.users[u].insecure_clone();
        self.send(&[self.stake_ix(u, amount)], &[&k])
    }
    fn unstake(&mut self, u: usize, amount: u64) -> Result<(), String> {
        let k = self.users[u].insecure_clone();
        self.send(&[self.unstake_ix(u, amount)], &[&k])
    }
    /// The admin (any wallet) seats `u`, bumping `bumped` if given.
    fn take_seat(&mut self, u: usize, bumped: Option<usize>) -> Result<(), String> {
        let k = self.admin.insecure_clone();
        let b = bumped.map(|i| self.users[i].pubkey());
        self.send(&[self.take_seat_ix(&k.pubkey(), u, b)], &[&k])
    }
    fn distribute(&mut self) -> Result<(), String> {
        let k = self.admin.insecure_clone();
        self.send(&[self.distribute_ix()], &[&k])
    }
    fn claim(&mut self, u: usize) -> Result<(), String> {
        let k = self.users[u].insecure_clone();
        self.send(&[self.claim_ix(u)], &[&k])
    }
    /// Stands in for a settled prize pool paying its 5% share.
    fn fund_rewards(&mut self, amount: u64) {
        let admin = self.admin.insecure_clone();
        MintTo::new(&mut self.svm, &admin, &self.mint, &reward_vault(&self.mint), amount).token_program_id(&self.tp).send().unwrap();
    }

    /// The vault invariants that must hold after every step.
    fn check_invariants(&self) {
        let c = self.config();
        assert!(self.balance(&stake_vault(&self.mint)) >= c.total_staked, "stake vault below total staked");
        assert!(self.balance(&reward_vault(&self.mint)) >= c.unclaimed, "reward vault below unclaimed");
        let b = self.board();
        let seated = b.seats.iter().filter(|s| s.owner != Pubkey::default()).count();
        assert_eq!(seated, b.filled as usize);
        let accrued: u64 = b.seats.iter().map(|s| s.accrued).sum();
        let claimable: u64 = (0..self.users.len()).filter_map(|u| self.staker(u)).map(|s| s.claimable).sum();
        assert_eq!(accrued + claimable, c.unclaimed, "unclaimed must equal what is owed");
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

/* ───────────────────────── Setup ───────────────────────── */

#[test]
fn only_the_upgrade_authority_can_initialize() {
    let mut env = Env::bare(SPL);
    let stranger = Keypair::new();
    env.svm.airdrop(&stranger.pubkey(), 1_000_000_000).unwrap();
    expect_err(env.send(&[env.init_ix(&stranger.pubkey())], &[&stranger]), "Unauthorized");
    let admin = env.admin.insecure_clone();
    env.send(&[env.init_ix(&admin.pubkey())], &[&admin]).unwrap();
    let c = env.config();
    assert_eq!(c.admin, pk(&admin.pubkey()));
    assert_eq!(c.mint, pk(&env.mint));
    assert_eq!(c.last_paid_day, D - 1, "the init day is the first payable day");
    assert!(env.send(&[env.init_ix(&admin.pubkey())], &[&admin]).is_err(), "cannot initialize twice");
}

/* ───────────────────────── Stake and unstake ───────────────────────── */

#[test]
fn stake_warms_and_unstake_returns_warming_first() {
    for tp in BOTH {
        let mut env = Env::new(tp, 1);
        let start = env.balance(&env.atas[0]);
        env.stake(0, 300 * TOK).unwrap();
        let s = env.staker(0).unwrap();
        assert_eq!((s.active, s.warming, s.warming_day, s.seat), (0, 300 * TOK, D, NO_SEAT), "{tp}");
        assert_eq!(env.balance(&stake_vault(&env.mint)), 300 * TOK);
        assert_eq!(env.config().total_staked, 300 * TOK);

        // Day D paid: the stake turns active. More stake on D+1 warms on its own.
        env.at(D + 1, 0);
        env.distribute().unwrap();
        env.stake(0, 100 * TOK).unwrap();
        let s = env.staker(0).unwrap();
        assert_eq!((s.active, s.warming, s.warming_day), (300 * TOK, 100 * TOK, D + 1));

        // 150 out: 100 from warming, then 50 from active.
        env.unstake(0, 150 * TOK).unwrap();
        let s = env.staker(0).unwrap();
        assert_eq!((s.active, s.warming), (250 * TOK, 0));
        assert_eq!(env.balance(&env.atas[0]), start - 250 * TOK);
        expect_err(env.unstake(0, 251 * TOK), "NotEnoughStaked");
        env.unstake(0, 250 * TOK).unwrap();
        assert_eq!(env.balance(&env.atas[0]), start);
        assert_eq!(env.config().total_staked, 0);
        env.check_invariants();
    }
}

#[test]
fn you_can_only_unstake_your_own_stake() {
    let mut env = Env::new(SPL, 2);
    env.stake(0, 100 * TOK).unwrap();
    // User 1 signs, but points at user 0's staker account and their own token account.
    let thief = env.users[1].insecure_clone();
    let mut ix = env.unstake_ix(1, 100 * TOK);
    ix.accounts[3] = w(staker_pda(&env.users[0].pubkey()));
    assert!(env.send(&[ix], &[&thief]).is_err());
    assert_eq!(env.staker(0).unwrap().warming, 100 * TOK);
}

/* ───────────────────────── Warm-up ───────────────────────── */

#[test]
fn stake_is_paid_only_after_a_full_day_active() {
    let mut env = Env::new(SPL, 2);
    // User 0 stakes early on D, user 1 one second before midnight.
    env.stake(0, 100 * TOK).unwrap();
    env.at(D, DAY - 1);
    env.stake(1, 100 * TOK).unwrap();
    env.fund_rewards(1_000);

    // Day D is paid at D+1: neither stake was active all of D, so the pot rolls.
    env.at(D + 1, 10);
    expect_err(env.take_seat(0, None), "NotEnoughStake");
    env.distribute().unwrap();
    assert_eq!(env.config().unclaimed, 0, "nobody was eligible for day D");
    env.take_seat(0, None).unwrap();
    env.take_seat(1, None).unwrap();

    // Day D+1 is paid at D+2: both active all day, so they split everything.
    env.at(D + 2, 10);
    env.distribute().unwrap();
    assert_eq!(env.owed(0), 500);
    assert_eq!(env.owed(1), 500);
    env.check_invariants();
}

#[test]
fn staking_again_before_the_payout_runs_delays_the_earlier_warming_stake() {
    let mut env = Env::new(SPL, 1);
    env.stake(0, 100 * TOK).unwrap();
    // Just after midnight, before day D has been paid, more stake goes in.
    env.at(D + 1, 5);
    env.stake(0, 1 * TOK).unwrap();
    let s = env.staker(0).unwrap();
    assert_eq!((s.active, s.warming, s.warming_day), (0, 101 * TOK, D + 1), "merged and moved to today");
    env.distribute().unwrap();
    expect_err(env.take_seat(0, None), "NotEnoughStake");
    // It counts once D+1 has been paid.
    env.at(D + 2, 5);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    assert_eq!(env.staker(0).unwrap().active, 101 * TOK);
}

#[test]
fn active_stake_pulled_before_the_payout_earns_nothing_that_day() {
    let mut env = Env::new(SPL, 2);
    env.stake(0, 300 * TOK).unwrap();
    env.stake(1, 100 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    env.take_seat(1, None).unwrap();
    env.fund_rewards(1_000);

    // User 0 pulls 200 of their 300 during D+1 and stakes it straight back.
    env.at(D + 1, 50_000);
    env.unstake(0, 200 * TOK).unwrap();
    env.stake(0, 200 * TOK).unwrap();
    env.at(D + 2, 0);
    env.distribute().unwrap();
    // Day D+1: 100 active each, so an even split. The re-staked 200 is warming.
    assert_eq!((env.owed(0), env.owed(1)), (500, 500));
    env.check_invariants();
}

/* ───────────────────────── Payouts ───────────────────────── */

#[test]
fn the_pot_is_split_by_stake_and_dust_rolls_over() {
    for tp in BOTH {
        let mut env = Env::new(tp, 3);
        for (u, amt) in [(0, 1), (1, 2), (2, 3)] {
            env.stake(u, amt * TOK).unwrap();
        }
        env.at(D + 1, 0);
        env.distribute().unwrap();
        for u in 0..3 {
            env.take_seat(u, None).unwrap();
        }
        env.fund_rewards(100);
        env.at(D + 2, 0);
        env.distribute().unwrap();
        assert_eq!((env.owed(0), env.owed(1), env.owed(2)), (16, 33, 50), "{tp}");
        assert_eq!(env.config().unclaimed, 99);

        // The 1 left over joins the next pot.
        env.fund_rewards(5);
        env.at(D + 3, 0);
        env.distribute().unwrap();
        assert_eq!((env.owed(0), env.owed(1), env.owed(2)), (17, 35, 53));
        env.check_invariants();
    }
}

#[test]
fn an_empty_board_rolls_the_pot_to_the_next_day() {
    let mut env = Env::new(SPL, 1);
    env.fund_rewards(700);
    env.at(D + 1, 0);
    env.distribute().unwrap();
    assert_eq!(env.config().unclaimed, 0);
    env.stake(0, 10 * TOK).unwrap();
    env.fund_rewards(300);
    env.at(D + 2, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    env.at(D + 3, 0);
    env.distribute().unwrap();
    assert_eq!(env.owed(0), 1_000, "both days' rewards, paid once someone was eligible");
}

#[test]
fn a_day_is_paid_once_and_only_after_it_ends() {
    let mut env = Env::new(SPL, 0);
    expect_err(env.distribute(), "DayNotOver");
    env.at(D, DAY - 1);
    expect_err(env.distribute(), "DayNotOver");
    env.at(D + 1, 0);
    env.distribute().unwrap();
    assert_eq!(env.config().last_paid_day, D);
    expect_err(env.distribute(), "DayNotOver");
}

#[test]
fn missed_days_are_paid_one_call_at_a_time() {
    let mut env = Env::new(SPL, 1);
    env.stake(0, 10 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    env.fund_rewards(900);
    // The crank was down for three days.
    env.at(D + 4, 0);
    env.distribute().unwrap();
    assert_eq!(env.owed(0), 900, "the first catch-up call pays everything waiting");
    env.distribute().unwrap();
    env.distribute().unwrap();
    assert_eq!(env.config().last_paid_day, D + 3);
    expect_err(env.distribute(), "DayNotOver");
    assert_eq!(env.owed(0), 900);
}

#[test]
fn claim_pays_what_was_earned_and_only_once() {
    for tp in BOTH {
        let mut env = Env::new(tp, 1);
        env.stake(0, 10 * TOK).unwrap();
        env.at(D + 1, 0);
        env.distribute().unwrap();
        env.take_seat(0, None).unwrap();
        env.fund_rewards(1_234);
        env.at(D + 2, 0);
        env.distribute().unwrap();
        let before = env.balance(&env.atas[0]);
        env.claim(0).unwrap();
        assert_eq!(env.balance(&env.atas[0]) - before, 1_234, "{tp}");
        assert_eq!(env.config().unclaimed, 0);
        expect_err(env.claim(0), "NothingToClaim");
        env.check_invariants();
    }
}

#[test]
fn rewards_can_be_claimed_after_unstaking_everything() {
    let mut env = Env::new(SPL, 1);
    env.stake(0, 10 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    env.fund_rewards(500);
    env.at(D + 2, 0);
    env.distribute().unwrap();
    env.unstake(0, 10 * TOK).unwrap();
    let s = env.staker(0).unwrap();
    assert_eq!((s.seat, s.claimable), (NO_SEAT, 500), "the freed seat's earnings moved to the staker");
    assert_eq!(env.board().filled, 0);
    env.check_invariants();
    let before = env.balance(&env.atas[0]);
    env.claim(0).unwrap();
    assert_eq!(env.balance(&env.atas[0]) - before, 500);
}

#[test]
fn principal_is_never_paid_out_as_rewards() {
    let mut env = Env::new(SPL, 2);
    env.stake(0, 1_000 * TOK).unwrap();
    env.stake(1, 10 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(1, None).unwrap();
    env.at(D + 2, 0);
    env.distribute().unwrap();
    // No rewards came in, so nothing is owed even with 1,010 tokens staked.
    assert_eq!(env.config().unclaimed, 0);
    expect_err(env.claim(1), "NothingToClaim");
    assert_eq!(env.balance(&stake_vault(&env.mint)), 1_010 * TOK);
}

/* ───────────────────────── The board ───────────────────────── */

/// Fills all 100 seats: user i stakes (i + 1) * 10 tokens. Returns the env on D+1, paid.
fn full_board() -> Env {
    seated(SEATS)
}

/// `n` users seated: user i stakes (i + 1) * 10 tokens. Grows the board to
/// fit when `n` is over the default. Returns the env on D+1, paid.
fn seated(n: usize) -> Env {
    let mut env = Env::new(SPL, n);
    if n > SEATS {
        env.set_board_size(n as u8).unwrap();
    }
    for u in 0..n {
        env.stake(u, (u as u64 + 1) * 10 * TOK).unwrap();
    }
    env.at(D + 1, 0);
    env.distribute().unwrap();
    for u in 0..n {
        env.take_seat(u, None).unwrap();
    }
    assert_eq!(env.board().filled as usize, n);
    env
}

#[test]
fn a_bigger_staker_bumps_the_smallest_seat_and_ties_keep_the_seat() {
    let mut env = full_board();
    env.fund_rewards(50_500);
    env.at(D + 2, 0);
    env.distribute().unwrap();
    let earned = env.owed(0);
    assert_eq!(earned, 10, "user 0 holds 10 of 50,500 tokens of board stake");

    // A newcomer with exactly the smallest seat's stake cannot bump it.
    let tie = env.add_user(1_000 * TOK);
    let big = env.add_user(1_000 * TOK);
    env.stake(tie, 10 * TOK).unwrap();
    env.stake(big, 11 * TOK).unwrap();
    env.at(D + 3, 0);
    env.distribute().unwrap();
    expect_err(env.take_seat(tie, Some(0)), "NotEnoughStake");

    // Naming anyone but the smallest seat's holder is refused.
    expect_err(env.take_seat(big, Some(1)), "WrongBumpedStaker");
    expect_err(env.take_seat(big, None), "WrongBumpedStaker");

    env.take_seat(big, Some(0)).unwrap();
    let s0 = env.staker(0).unwrap();
    assert_eq!(s0.seat, NO_SEAT);
    assert!(s0.claimable >= earned, "the bumped staker keeps what their seat earned");
    assert_eq!(env.staker(big).unwrap().seat, 0, "the newcomer takes the freed seat");
    assert_eq!(env.board().filled as usize, SEATS);
    env.check_invariants();

    // The bumped staker can still claim, and can come back with more stake.
    env.claim(0).unwrap();
    assert_eq!(env.owed(0), 0);
}

#[test]
fn a_seated_staker_cannot_take_a_second_seat() {
    let mut env = Env::new(SPL, 1);
    env.stake(0, 10 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    expect_err(env.take_seat(0, None), "AlreadySeated");
    assert_eq!(env.board().filled, 1);
}

#[test]
fn a_seat_follows_its_staker_through_stake_and_unstake() {
    let mut env = Env::new(SPL, 1);
    env.stake(0, 10 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    env.stake(0, 5 * TOK).unwrap();
    env.unstake(0, 2 * TOK).unwrap();
    let s = env.staker(0).unwrap();
    let seat = env.board().seats[s.seat as usize];
    assert_eq!((seat.active, seat.warming, seat.warming_day), (s.active, s.warming, s.warming_day));
    assert_eq!((s.active, s.warming), (10 * TOK, 3 * TOK));
}

/* ───────────────────────── Admin ───────────────────────── */

#[test]
fn pause_stops_new_stake_and_seats_but_never_withdrawals() {
    let mut env = Env::new(SPL, 2);
    env.stake(0, 10 * TOK).unwrap();
    env.stake(1, 10 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    env.fund_rewards(100);
    let admin = env.admin.insecure_clone();
    env.send(&[env.update_ix(&admin.pubkey(), Some(true), None)], &[&admin]).unwrap();

    expect_err(env.stake(0, TOK), "Paused");
    expect_err(env.take_seat(1, None), "Paused");
    env.at(D + 2, 0);
    env.distribute().unwrap();
    env.claim(0).unwrap();
    env.unstake(0, 10 * TOK).unwrap();
    env.unstake(1, 10 * TOK).unwrap();
    assert_eq!(env.config().total_staked, 0);
}

#[test]
fn only_the_admin_can_pause_and_handover_needs_acceptance() {
    let mut env = Env::new(SPL, 1);
    let stranger = env.users[0].insecure_clone();
    expect_err(env.send(&[env.update_ix(&stranger.pubkey(), Some(true), None)], &[&stranger]), "Unauthorized");
    assert!(!env.config().paused);

    let admin = env.admin.insecure_clone();
    let next = Keypair::new();
    env.svm.airdrop(&next.pubkey(), 1_000_000_000).unwrap();
    env.send(&[env.update_ix(&admin.pubkey(), None, Some(pk(&next.pubkey())))], &[&admin]).unwrap();
    let accept = |who: &Keypair| Instruction { program_id: pid(), accounts: vec![rs(who.pubkey()), w(config_pda())], data: ix::AcceptAdmin {}.data() };
    expect_err(env.send(&[accept(&stranger)], &[&stranger]), "NotPendingAdmin");
    env.send(&[accept(&next)], &[&next]).unwrap();
    assert_eq!(env.config().admin, pk(&next.pubkey()));
    expect_err(env.send(&[env.update_ix(&admin.pubkey(), Some(true), None)], &[&admin]), "Unauthorized");
}

#[test]
fn the_mint_can_only_change_when_nothing_is_staked_or_owed() {
    let mut env = Env::new(SPL, 1);
    let admin = env.admin.insecure_clone();
    let other = CreateMint::new(&mut env.svm, &admin).decimals(DEC).token_program_id(&env.tp).send().unwrap();
    let set_mint = |env: &Env| Instruction {
        program_id: pid(),
        accounts: vec![
            ws(admin.pubkey()),
            w(config_pda()),
            r(board_pda()),
            w(stake_vault(&other)),
            w(reward_vault(&other)),
            r(other),
            r(env.tp),
            r(addr(SYS)),
        ],
        data: ix::SetMint {}.data(),
    };
    env.stake(0, 10 * TOK).unwrap();
    expect_err(env.send(&[set_mint(&env)], &[&admin]), "NotEmpty");

    // Staked and seated, then earned: still blocked until claimed.
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();
    env.fund_rewards(10);
    env.at(D + 2, 0);
    env.distribute().unwrap();
    env.unstake(0, 10 * TOK).unwrap();
    expect_err(env.send(&[set_mint(&env)], &[&admin]), "NotEmpty");
    env.claim(0).unwrap();
    env.send(&[set_mint(&env)], &[&admin]).unwrap();
    assert_eq!(env.config().mint, pk(&other));
    assert_eq!(env.balance(&reward_vault(&other)), 0);
}

#[test]
fn an_empty_staker_account_can_be_closed_for_its_rent() {
    let mut env = Env::new(SPL, 1);
    env.stake(0, 10 * TOK).unwrap();
    let who = env.users[0].insecure_clone();
    let close = Instruction { program_id: pid(), accounts: vec![ws(who.pubkey()), w(staker_pda(&who.pubkey()))], data: ix::CloseStaker {}.data() };
    expect_err(env.send(&[close.clone()], &[&who]), "NotEmpty");
    env.unstake(0, 10 * TOK).unwrap();
    let lamports = env.svm.get_balance(&who.pubkey()).unwrap();
    env.send(&[close], &[&who]).unwrap();
    assert!(env.svm.get_balance(&who.pubkey()).unwrap() > lamports);
    assert!(env.staker(0).is_none());
    // Staking again starts a fresh account.
    env.stake(0, TOK).unwrap();
    assert_eq!(env.staker(0).unwrap().seat, NO_SEAT);
}

/* ───────────────────────── Board size and payout time ───────────────────────── */

#[test]
fn only_the_admin_sets_board_size_and_payout_hour_within_limits() {
    let mut env = Env::new(SPL, 1);
    let c = env.config();
    assert_eq!((c.board_size, c.payout_hour), (100, 0), "100 seats at 00:00 UTC to start");
    let u = env.users[0].insecure_clone();
    expect_err(env.send(&[env.settings_ix(&u.pubkey(), None, None, Some(50), None)], &[&u]), "Unauthorized");
    expect_err(env.send(&[env.settings_ix(&u.pubkey(), None, None, None, Some(18))], &[&u]), "Unauthorized");
    expect_err(env.set_board_size(0), "BadBoardSize");
    expect_err(env.set_board_size(MAX_SEATS as u8 + 1), "BadBoardSize");
    expect_err(env.set_payout_hour(24), "BadPayoutHour");
    env.set_board_size(MAX_SEATS as u8).unwrap();
    env.set_board_size(1).unwrap();
    assert_eq!(env.config().board_size, 1);
}

#[test]
fn a_bigger_board_seats_more_without_bumping() {
    let mut env = full_board();
    let extra = env.add_user(1_000 * TOK);
    env.stake(extra, 1 * TOK).unwrap();
    env.at(D + 2, 0);
    env.distribute().unwrap();
    expect_err(env.take_seat(extra, None), "NotEnoughStake");
    env.set_board_size(101).unwrap();
    env.take_seat(extra, None).unwrap();
    assert_eq!(env.board().filled, 101);
    assert_eq!(env.staker(0).unwrap().seat, 0, "nobody was bumped");
    env.check_invariants();
}

#[test]
fn a_full_150_seat_board_pays_out() {
    let mut env = seated(MAX_SEATS);
    env.fund_rewards(1_000_000);
    env.at(D + 2, 0);
    env.distribute().unwrap();
    // 150 seats stake 10..=1,500 tokens: 113,250 in all.
    assert_eq!(env.owed(MAX_SEATS - 1), 1_000_000 * 1_500 / 113_250);
    assert_eq!(env.owed(0), 1_000_000 * 10 / 113_250);
    env.check_invariants();
}

#[test]
fn shrinking_the_board_trims_the_smallest_seats_before_the_next_payout() {
    let mut env = full_board();
    env.fund_rewards(50_500);
    env.at(D + 2, 0);
    env.distribute().unwrap();
    let earned0 = env.owed(0);
    assert!(earned0 > 0);

    expect_err(env.trim(0), "BoardNotOverSize");
    env.set_board_size(98).unwrap();
    env.fund_rewards(50_500);
    env.at(D + 3, 0);
    expect_err(env.distribute(), "BoardOverSize");

    // Only the smallest seat can go: user 0, then user 1.
    expect_err(env.trim(5), "WrongBumpedStaker");
    env.trim(0).unwrap();
    expect_err(env.distribute(), "BoardOverSize");
    env.trim(1).unwrap();
    expect_err(env.trim(2), "BoardNotOverSize");
    assert_eq!(env.board().filled, 98);

    let s0 = env.staker(0).unwrap();
    assert_eq!(s0.seat, NO_SEAT);
    assert_eq!(s0.claimable, earned0, "a trimmed staker keeps what their seat earned");
    assert_eq!(s0.active, 10 * TOK, "and keeps their stake");
    env.distribute().unwrap();
    assert_eq!(env.owed(0), earned0, "but earns nothing more off the board");
    env.check_invariants();
    env.claim(0).unwrap();

    // A newcomer now has to beat the smallest of the 98, user 2 with 30.
    let big = env.add_user(1_000 * TOK);
    env.stake(big, 31 * TOK).unwrap();
    env.at(D + 4, 0);
    env.distribute().unwrap();
    expect_err(env.take_seat(big, None), "WrongBumpedStaker");
    env.take_seat(big, Some(2)).unwrap();
    assert_eq!(env.board().filled, 98);
}

#[test]
fn the_payout_hour_moves_the_end_of_each_day() {
    let mut env = Env::new(SPL, 1);
    env.stake(0, 10 * TOK).unwrap();
    env.at(D + 1, 0);
    env.distribute().unwrap();
    env.take_seat(0, None).unwrap();

    // At 17:00 the 00:00 schedule says day D+1 and an 18:00 one says D: refused.
    env.at(D + 1, 17 * 3_600);
    expect_err(env.set_payout_hour(18), "PayoutHourNotNow");
    // At 18:00 both say D+1.
    env.at(D + 1, 18 * 3_600);
    env.set_payout_hour(18).unwrap();
    assert_eq!(env.config().payout_hour, 18);

    // Day D+1 now ends at 18:00 on D+2, not at midnight.
    env.fund_rewards(1_000);
    env.at(D + 2, 3_600);
    expect_err(env.distribute(), "DayNotOver");
    env.at(D + 2, 18 * 3_600 - 1);
    expect_err(env.distribute(), "DayNotOver");
    env.at(D + 2, 18 * 3_600);
    env.distribute().unwrap();
    assert_eq!(env.config().last_paid_day, D + 1);
    assert_eq!(env.owed(0), 1_000);
    expect_err(env.distribute(), "DayNotOver");
    env.check_invariants();
}

#[test]
fn warm_up_follows_the_payout_hour() {
    let mut env = Env::new(SPL, 2);
    env.at(D, 20 * 3_600);
    env.set_payout_hour(18).unwrap();
    env.stake(0, 10 * TOK).unwrap();
    // 17:00 next day is still payout day D on an 18:00 schedule.
    env.at(D + 1, 17 * 3_600);
    env.stake(1, 10 * TOK).unwrap();
    assert_eq!(env.staker(0).unwrap().warming_day, D);
    assert_eq!(env.staker(1).unwrap().warming_day, D);

    env.at(D + 1, 18 * 3_600);
    env.distribute().unwrap(); // pays day D
    env.take_seat(0, None).unwrap();
    env.take_seat(1, None).unwrap();
    env.fund_rewards(1_000);
    env.at(D + 2, 18 * 3_600);
    env.distribute().unwrap(); // pays day D+1
    assert_eq!(env.owed(0), 500, "both were in before day D+1 started at 18:00");
    assert_eq!(env.owed(1), 500);
}

#[test]
fn moving_the_payout_earlier_never_pays_a_day_twice() {
    let mut env = Env::new(SPL, 1);
    env.at(D, 20 * 3_600);
    env.set_payout_hour(18).unwrap();
    env.stake(0, 10 * TOK).unwrap();
    env.at(D + 1, 18 * 3_600);
    env.distribute().unwrap(); // day D, ended 18:00 on D+1
    env.take_seat(0, None).unwrap();
    // Back to midnight at 20:00 on D+1, when both schedules say D+1.
    env.at(D + 1, 20 * 3_600);
    env.set_payout_hour(0).unwrap();
    expect_err(env.distribute(), "DayNotOver");
    env.fund_rewards(1_000);
    // Day D+1 now ends at midnight, six hours after the last payout.
    env.at(D + 2, 0);
    env.distribute().unwrap();
    assert_eq!(env.config().last_paid_day, D + 1);
    expect_err(env.distribute(), "DayNotOver");
    assert_eq!(env.owed(0), 1_000);
}
