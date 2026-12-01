//! Staking pool for DopeWarsOnSOL. See docs/staking.md.
//!
//! Holders stake the game token. Settled prize pools send 5% to the reward
//! vault, and once a day the whole unallocated reward is split across the
//! board seats (100 by default, set by the admin) by active stake. New stake
//! is "warming" and only counts from the first payout day after it was
//! staked, so it has to sit through a full day before it is paid. Rewards
//! accrue on chain until claimed.
//!
//! Timing: a day runs from one payout time to the next. The admin sets the
//! payout time as an hour of the day, UTC (0 by default). Day `d` is
//! `floor((unix_time - payout_hour * 3600) / 86400)`. `distribute` pays the oldest
//! unpaid day `U = last_paid_day + 1` once it has ended. Stake counts for day
//! `U` if it was staked on a day `<= last_paid_day` (before `U` began) and is
//! still staked when `U` is paid. Warming stake becomes active by that same
//! rule, everywhere, so a seat's copy of a staker's amounts always matches.

use anchor_lang::prelude::*;
use anchor_spl::token_interface::{self, Mint, TokenAccount, TokenInterface, TransferChecked};

declare_id!("9tPxWpc3LYaDdpmVpW1juVNTTZrwyDNiEbKFsfNDsQHw");

// Contact and source details that wallets and explorers read from the program itself.
#[cfg(not(feature = "no-entrypoint"))]
solana_security_txt::security_txt! {
    name: "DopeWarsOnSOL staking pool",
    project_url: "https://dopewarsonsol.com",
    contacts: "link:https://t.me/dopewarsonsol,link:https://dopewarsonsol.com",
    policy: "https://github.com/fphxgallery/dopewars-programs/blob/main/SECURITY.md",
    preferred_languages: "en",
    source_code: "https://github.com/fphxgallery/dopewars-programs"
}

pub const DAY: i64 = 86_400;
/// Seats the board account has room for. An account created by a program
/// can be at most 10 KB, which fits 150 seats.
pub const MAX_SEATS: usize = 150;
pub const DEFAULT_BOARD_SIZE: u8 = 100;
/// `Staker::seat` when the staker has no seat.
pub const NO_SEAT: u8 = u8::MAX;

pub const CONFIG_SEED: &[u8] = b"stake_config";
pub const BOARD_SEED: &[u8] = b"board";
pub const STAKE_VAULT_SEED: &[u8] = b"stake_vault";
pub const REWARD_VAULT_SEED: &[u8] = b"reward_vault";
pub const STAKER_SEED: &[u8] = b"staker";

/// The payout day `unix` falls in, for a payout at `payout_hour` UTC.
pub fn day_of(unix: i64, payout_hour: u8) -> u64 {
    (unix - payout_hour as i64 * 3600).div_euclid(DAY) as u64
}

impl StakeConfig {
    pub fn today(&self) -> Result<u64> {
        Ok(day_of(Clock::get()?.unix_timestamp, self.payout_hour))
    }
}

/// Moves warming stake into active once a payout day has started after it
/// was staked: `warming_day <= last_paid_day`. Seats and stakers both use it.
macro_rules! impl_mature {
    ($t:ty) => {
        impl $t {
            pub fn mature(&mut self, last_paid_day: u64) -> Result<()> {
                if self.warming > 0 && self.warming_day <= last_paid_day {
                    self.active = self.active.checked_add(self.warming).ok_or(StakeError::Overflow)?;
                    self.warming = 0;
                }
                Ok(())
            }
        }
    };
}
impl_mature!(Seat);
impl_mature!(Staker);

/// Stake on `seat` that would count for the next payout.
pub fn eligible(seat: &Seat, last_paid_day: u64) -> u64 {
    if seat.warming > 0 && seat.warming_day <= last_paid_day {
        seat.active.saturating_add(seat.warming)
    } else {
        seat.active
    }
}

/// The occupied seat with the least eligible stake; the lowest index among
/// equals. None when the board is empty.
pub fn smallest_seat(board: &Board, last_paid_day: u64) -> Option<usize> {
    let mut min: Option<usize> = None;
    for (i, seat) in board.seats.iter().enumerate() {
        if seat.owner == Pubkey::default() {
            continue;
        }
        if min.map_or(true, |m| eligible(seat, last_paid_day) < eligible(&board.seats[m], last_paid_day)) {
            min = Some(i);
        }
    }
    min
}

/// Each seat's share of `pot`, pro-rata by `stakes`, rounded down. The
/// remainder stays in the vault for the next payout.
pub fn shares(pot: u64, stakes: &[u64]) -> Vec<u64> {
    let total: u128 = stakes.iter().map(|s| *s as u128).sum();
    if total == 0 {
        return vec![0; stakes.len()];
    }
    stakes.iter().map(|s| (pot as u128 * *s as u128 / total) as u64).collect()
}

#[program]
pub mod stake_pool {
    use super::*;

    /// One-time setup by the program's upgrade authority, who becomes admin.
    /// The first payable day is the day of initialization. The board starts
    /// at 100 seats with payouts at 00:00 UTC.
    pub fn initialize(ctx: Context<Initialize>) -> Result<()> {
        let today = day_of(Clock::get()?.unix_timestamp, 0);
        let c = &mut ctx.accounts.config;
        c.admin = ctx.accounts.admin.key();
        c.pending_admin = None;
        c.mint = ctx.accounts.mint.key();
        c.token_program = ctx.accounts.token_program.key();
        c.paused = false;
        c.last_paid_day = today - 1;
        c.total_staked = 0;
        c.unclaimed = 0;
        c.board_size = DEFAULT_BOARD_SIZE;
        c.payout_hour = 0;
        c.bump = ctx.bumps.config;
        ctx.accounts.board.load_init()?;
        Ok(())
    }

    /// Admin: pause new stakes and seat-taking (unstake, claim and payouts
    /// always keep working), resize the board, move the payout time, or
    /// propose a new admin.
    ///
    /// Shrinking the board below the seats in use leaves the smallest extra
    /// seats to be freed with `trim_seat` before the next payout.
    ///
    /// The payout time can only move at a time of day when the old and the
    /// new schedule agree on today's date: before both payout times or after
    /// both. Day
    /// numbers then carry straight over, so no day is paid twice or skipped,
    /// and new stake still sits through one payout before it counts. The one
    /// day that spans the change is shorter or longer than 24 hours.
    pub fn update_config(
        ctx: Context<AdminOnly>,
        paused: Option<bool>,
        new_admin: Option<Pubkey>,
        board_size: Option<u8>,
        payout_hour: Option<u8>,
    ) -> Result<()> {
        let c = &mut ctx.accounts.config;
        if let Some(p) = paused {
            c.paused = p;
        }
        if let Some(n) = board_size {
            require!(n >= 1 && n as usize <= MAX_SEATS, StakeError::BadBoardSize);
            c.board_size = n;
        }
        if let Some(h) = payout_hour {
            require!(h < 24, StakeError::BadPayoutHour);
            let now = Clock::get()?.unix_timestamp;
            require!(day_of(now, h) == day_of(now, c.payout_hour), StakeError::PayoutHourNotNow);
            c.payout_hour = h;
        }
        if let Some(a) = new_admin {
            c.pending_admin = Some(a);
        }
        Ok(())
    }

    pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
        let c = &mut ctx.accounts.config;
        require!(c.pending_admin == Some(ctx.accounts.new_admin.key()), StakeError::NotPendingAdmin);
        c.admin = ctx.accounts.new_admin.key();
        c.pending_admin = None;
        Ok(())
    }

    /// Admin: switch to a new token. Only while nothing is staked or owed;
    /// the new mint gets its own vaults. Anything left in the old reward
    /// vault (rounding dust, unpaid pot) stays there.
    pub fn set_mint(ctx: Context<SetMint>) -> Result<()> {
        let c = &mut ctx.accounts.config;
        require!(c.total_staked == 0 && c.unclaimed == 0, StakeError::NotEmpty);
        require!(ctx.accounts.board.load()?.filled == 0, StakeError::NotEmpty);
        c.mint = ctx.accounts.mint.key();
        c.token_program = ctx.accounts.token_program.key();
        Ok(())
    }

    /// Adds `amount` to the caller's warming stake. It counts from the first
    /// payout day that starts after today.
    pub fn stake(ctx: Context<Stake>, amount: u64) -> Result<()> {
        require!(amount > 0, StakeError::ZeroAmount);
        let config = &mut ctx.accounts.config;
        let today = config.today()?;
        require!(!config.paused, StakeError::Paused);

        let staker = &mut ctx.accounts.staker;
        if staker.owner == Pubkey::default() {
            staker.owner = ctx.accounts.owner.key();
            staker.seat = NO_SEAT;
            staker.bump = ctx.bumps.staker;
        }
        staker.mature(config.last_paid_day)?;
        // Anything still warming was staked after the last paid day, so moving
        // its day up to today can only delay it, never pay it early.
        staker.warming = staker.warming.checked_add(amount).ok_or(StakeError::Overflow)?;
        staker.warming_day = today;
        config.total_staked = config.total_staked.checked_add(amount).ok_or(StakeError::Overflow)?;

        token_interface::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.owner_token.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.stake_vault.to_account_info(),
                    authority: ctx.accounts.owner.to_account_info(),
                },
            ),
            amount,
            ctx.accounts.mint.decimals,
        )?;

        let mut board = ctx.accounts.board.load_mut()?;
        sync_seat(&mut board, staker)?;
        emit!(Staked { owner: staker.owner, amount, warming: staker.warming, active: staker.active });
        Ok(())
    }

    /// Returns `amount` to the owner, taken from warming stake first. Works
    /// while paused. A seat left empty is freed, keeping what it earned.
    pub fn unstake(ctx: Context<Unstake>, amount: u64) -> Result<()> {
        require!(amount > 0, StakeError::ZeroAmount);
        let config = &mut ctx.accounts.config;
        let staker = &mut ctx.accounts.staker;
        staker.mature(config.last_paid_day)?;
        let staked = staker.active.checked_add(staker.warming).ok_or(StakeError::Overflow)?;
        require!(amount <= staked, StakeError::NotEnoughStaked);
        let from_warming = amount.min(staker.warming);
        staker.warming -= from_warming;
        staker.active -= amount - from_warming;
        config.total_staked = config.total_staked.checked_sub(amount).ok_or(StakeError::Overflow)?;

        let seeds: &[&[u8]] = &[CONFIG_SEED, &[config.bump]];
        token_interface::transfer_checked(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.stake_vault.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.owner_token.to_account_info(),
                    authority: config.to_account_info(),
                },
                &[seeds],
            ),
            amount,
            ctx.accounts.mint.decimals,
        )?;

        let mut board = ctx.accounts.board.load_mut()?;
        if staker.seat != NO_SEAT && staker.active == 0 && staker.warming == 0 {
            free_seat(&mut board, staker)?;
        } else {
            sync_seat(&mut board, staker)?;
        }
        emit!(Unstaked { owner: staker.owner, amount, warming: staker.warming, active: staker.active });
        Ok(())
    }

    /// Puts a staker with no seat on the board: into an empty seat, or by
    /// bumping the seat with the least stake if theirs is strictly more.
    /// Anyone can call it; the game server runs it for stakers.
    pub fn take_seat(ctx: Context<TakeSeat>) -> Result<()> {
        let config = &ctx.accounts.config;
        require!(!config.paused, StakeError::Paused);
        let last_paid = config.last_paid_day;
        let challenger = &mut ctx.accounts.challenger;
        require!(challenger.seat == NO_SEAT, StakeError::AlreadySeated);
        challenger.mature(last_paid)?;
        require!(challenger.active > 0, StakeError::NotEnoughStake);

        let mut board = ctx.accounts.board.load_mut()?;
        let idx = if board.filled < config.board_size {
            board.seats.iter().position(|s| s.owner == Pubkey::default()).ok_or(StakeError::BoardCorrupt)?
        } else {
            let min = smallest_seat(&board, last_paid).ok_or(StakeError::BoardCorrupt)?;
            require!(challenger.active > eligible(&board.seats[min], last_paid), StakeError::NotEnoughStake);
            let bumped = ctx.accounts.bumped.as_mut().ok_or(StakeError::WrongBumpedStaker)?;
            require_keys_eq!(bumped.owner, board.seats[min].owner, StakeError::WrongBumpedStaker);
            free_seat(&mut board, bumped)?;
            emit!(SeatLost { seat: min as u8, owner: bumped.owner });
            min
        };

        board.seats[idx] = Seat { owner: challenger.owner, accrued: 0, ..Seat::default() };
        board.filled += 1;
        challenger.seat = idx as u8;
        sync_seat(&mut board, challenger)?;
        emit!(SeatTaken { seat: idx as u8, owner: challenger.owner, active: challenger.active });
        Ok(())
    }

    /// Frees the smallest seat while more seats are in use than the board
    /// size allows, after the admin shrank it. What the seat earned stays
    /// claimable. Anyone can call it; the game server runs it.
    pub fn trim_seat(ctx: Context<TrimSeat>) -> Result<()> {
        let config = &ctx.accounts.config;
        let mut board = ctx.accounts.board.load_mut()?;
        require!(board.filled > config.board_size, StakeError::BoardNotOverSize);
        let min = smallest_seat(&board, config.last_paid_day).ok_or(StakeError::BoardCorrupt)?;
        let bumped = &mut ctx.accounts.bumped;
        require_keys_eq!(bumped.owner, board.seats[min].owner, StakeError::WrongBumpedStaker);
        free_seat(&mut board, bumped)?;
        emit!(SeatLost { seat: min as u8, owner: bumped.owner });
        Ok(())
    }

    /// Pays the oldest unpaid day once it has ended: everything in the reward
    /// vault not already owed is split across the seats by eligible stake.
    /// With nobody eligible it rolls to the next day. Anyone can call it.
    /// Waits for `trim_seat` while the board is over its size.
    pub fn distribute(ctx: Context<Distribute>) -> Result<()> {
        let config = &mut ctx.accounts.config;
        let today = config.today()?;
        let day = config.last_paid_day + 1;
        require!(day < today, StakeError::DayNotOver);

        let pot = ctx.accounts.reward_vault.amount.saturating_sub(config.unclaimed);
        let mut board = ctx.accounts.board.load_mut()?;
        require!(board.filled <= config.board_size, StakeError::BoardOverSize);
        let last_paid = config.last_paid_day;
        for seat in board.seats.iter_mut().filter(|s| s.owner != Pubkey::default()) {
            seat.mature(last_paid)?;
        }
        let stakes: Vec<u64> = board.seats.iter().map(|s| s.active).collect();
        let total: u64 = stakes.iter().try_fold(0u64, |a, s| a.checked_add(*s)).ok_or(StakeError::Overflow)?;
        let mut paid = 0u64;
        for (seat, share) in board.seats.iter_mut().zip(shares(pot, &stakes)) {
            seat.accrued = seat.accrued.checked_add(share).ok_or(StakeError::Overflow)?;
            paid += share;
        }
        config.unclaimed = config.unclaimed.checked_add(paid).ok_or(StakeError::Overflow)?;
        config.last_paid_day = day;
        emit!(Distributed { day, pot, paid, seats: board.filled, total_active: total });
        Ok(())
    }

    /// Pays the owner everything they have earned: from their seat and from
    /// seats they have lost. Closes the staker account once it is empty.
    pub fn claim(ctx: Context<Claim>) -> Result<()> {
        let config = &mut ctx.accounts.config;
        let staker = &mut ctx.accounts.staker;
        let mut amount = staker.claimable;
        staker.claimable = 0;
        if staker.seat != NO_SEAT {
            let mut board = ctx.accounts.board.load_mut()?;
            let seat = &mut board.seats[staker.seat as usize];
            require_keys_eq!(seat.owner, staker.owner, StakeError::BoardCorrupt);
            amount = amount.checked_add(seat.accrued).ok_or(StakeError::Overflow)?;
            seat.accrued = 0;
        }
        require!(amount > 0, StakeError::NothingToClaim);
        config.unclaimed = config.unclaimed.checked_sub(amount).ok_or(StakeError::Overflow)?;

        let seeds: &[&[u8]] = &[CONFIG_SEED, &[config.bump]];
        token_interface::transfer_checked(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.reward_vault.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.owner_token.to_account_info(),
                    authority: config.to_account_info(),
                },
                &[seeds],
            ),
            amount,
            ctx.accounts.mint.decimals,
        )?;
        emit!(Claimed { owner: staker.owner, amount });
        Ok(())
    }

    /// Closes an empty staker account and returns its rent to the owner.
    pub fn close_staker(ctx: Context<CloseStaker>) -> Result<()> {
        let s = &ctx.accounts.staker;
        require!(s.active == 0 && s.warming == 0 && s.claimable == 0 && s.seat == NO_SEAT, StakeError::NotEmpty);
        Ok(())
    }
}

/// Copies a seated staker's amounts to their seat.
fn sync_seat(board: &mut Board, staker: &Staker) -> Result<()> {
    if staker.seat == NO_SEAT {
        return Ok(());
    }
    let seat = &mut board.seats[staker.seat as usize];
    require_keys_eq!(seat.owner, staker.owner, StakeError::BoardCorrupt);
    seat.active = staker.active;
    seat.warming = staker.warming;
    seat.warming_day = staker.warming_day;
    Ok(())
}

/// Takes the staker off their seat; what the seat earned becomes claimable.
fn free_seat(board: &mut Board, staker: &mut Staker) -> Result<()> {
    let idx = staker.seat as usize;
    let seat = board.seats[idx];
    require_keys_eq!(seat.owner, staker.owner, StakeError::BoardCorrupt);
    staker.claimable = staker.claimable.checked_add(seat.accrued).ok_or(StakeError::Overflow)?;
    staker.seat = NO_SEAT;
    board.seats[idx] = Seat::default();
    board.filled -= 1;
    Ok(())
}

/* ───────────────────────── Accounts ───────────────────────── */

#[derive(Accounts)]
pub struct Initialize<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + StakeConfig::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(init, payer = admin, space = 8 + std::mem::size_of::<Board>(), seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    #[account(
        init,
        payer = admin,
        seeds = [STAKE_VAULT_SEED, mint.key().as_ref()],
        bump,
        token::mint = mint,
        token::authority = config,
        token::token_program = token_program,
    )]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init,
        payer = admin,
        seeds = [REWARD_VAULT_SEED, mint.key().as_ref()],
        bump,
        token::mint = mint,
        token::authority = config,
        token::token_program = token_program,
    )]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()) @ StakeError::Unauthorized)]
    pub program: Program<'info, crate::program::StakePool>,
    #[account(constraint = program_data.upgrade_authority_address == Some(admin.key()) @ StakeError::Unauthorized)]
    pub program_data: Account<'info, ProgramData>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct AdminOnly<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ StakeError::Unauthorized)]
    pub config: Box<Account<'info, StakeConfig>>,
}

#[derive(Accounts)]
pub struct AcceptAdmin<'info> {
    pub new_admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, StakeConfig>>,
}

#[derive(Accounts)]
pub struct SetMint<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ StakeError::Unauthorized)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    // Vault token accounts are PDAs that are never closed, so reusing one
    // when switching back to an earlier mint is safe.
    #[account(
        init_if_needed,
        payer = admin,
        seeds = [STAKE_VAULT_SEED, mint.key().as_ref()],
        bump,
        token::mint = mint,
        token::authority = config,
        token::token_program = token_program,
    )]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init_if_needed,
        payer = admin,
        seeds = [REWARD_VAULT_SEED, mint.key().as_ref()],
        bump,
        token::mint = mint,
        token::authority = config,
        token::token_program = token_program,
    )]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Stake<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(mut, seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    // A fresh account is all zeros; a closed one is recreated the same way.
    #[account(
        init_if_needed,
        payer = owner,
        space = 8 + Staker::INIT_SPACE,
        seeds = [STAKER_SEED, owner.key().as_ref()],
        bump,
    )]
    pub staker: Box<Account<'info, Staker>>,
    #[account(mut, token::mint = mint, token::authority = owner, token::token_program = token_program)]
    pub owner_token: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [STAKE_VAULT_SEED, mint.key().as_ref()], bump)]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.mint @ StakeError::WrongMint)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(address = config.token_program @ StakeError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct Unstake<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(mut, seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    #[account(mut, seeds = [STAKER_SEED, owner.key().as_ref()], bump = staker.bump, has_one = owner @ StakeError::Unauthorized)]
    pub staker: Box<Account<'info, Staker>>,
    #[account(mut, token::mint = mint, token::authority = owner, token::token_program = token_program)]
    pub owner_token: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [STAKE_VAULT_SEED, mint.key().as_ref()], bump)]
    pub stake_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.mint @ StakeError::WrongMint)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(address = config.token_program @ StakeError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct TakeSeat<'info> {
    pub caller: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(mut, seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    #[account(mut, seeds = [STAKER_SEED, challenger.owner.as_ref()], bump = challenger.bump)]
    pub challenger: Box<Account<'info, Staker>>,
    /// The holder of the smallest seat; needed only when the board is full.
    #[account(mut, seeds = [STAKER_SEED, bumped.owner.as_ref()], bump = bumped.bump)]
    pub bumped: Option<Box<Account<'info, Staker>>>,
}

#[derive(Accounts)]
pub struct TrimSeat<'info> {
    pub caller: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(mut, seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    /// The holder of the smallest seat.
    #[account(mut, seeds = [STAKER_SEED, bumped.owner.as_ref()], bump = bumped.bump)]
    pub bumped: Box<Account<'info, Staker>>,
}

#[derive(Accounts)]
pub struct Distribute<'info> {
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(mut, seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    #[account(seeds = [REWARD_VAULT_SEED, config.mint.as_ref()], bump)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
}

#[derive(Accounts)]
pub struct Claim<'info> {
    pub owner: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, StakeConfig>>,
    #[account(mut, seeds = [BOARD_SEED], bump)]
    pub board: AccountLoader<'info, Board>,
    #[account(mut, seeds = [STAKER_SEED, owner.key().as_ref()], bump = staker.bump, has_one = owner @ StakeError::Unauthorized)]
    pub staker: Box<Account<'info, Staker>>,
    #[account(mut, token::mint = mint, token::authority = owner, token::token_program = token_program)]
    pub owner_token: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [REWARD_VAULT_SEED, mint.key().as_ref()], bump)]
    pub reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.mint @ StakeError::WrongMint)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(address = config.token_program @ StakeError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct CloseStaker<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(mut, seeds = [STAKER_SEED, owner.key().as_ref()], bump = staker.bump, has_one = owner @ StakeError::Unauthorized, close = owner)]
    pub staker: Box<Account<'info, Staker>>,
}

/* ───────────────────────── State ───────────────────────── */

#[account]
#[derive(InitSpace)]
pub struct StakeConfig {
    pub admin: Pubkey,
    pub pending_admin: Option<Pubkey>,
    pub mint: Pubkey,
    pub token_program: Pubkey,
    pub paused: bool,
    /// The last day whose pot has been split across the board.
    pub last_paid_day: u64,
    /// Principal in the stake vault.
    pub total_staked: u64,
    /// Rewards handed out but not yet claimed (seat accruals plus claimables).
    pub unclaimed: u64,
    /// Seats paid each day, 1 to MAX_SEATS.
    pub board_size: u8,
    /// Hour of the day, UTC, when each payout day ends.
    pub payout_hour: u8,
    pub bump: u8,
}

/// One board seat. Empty when `owner` is the default key. `active`,
/// `warming` and `warming_day` mirror the owner's `Staker`.
#[zero_copy]
#[derive(Default, Debug)]
pub struct Seat {
    pub owner: Pubkey,
    pub active: u64,
    pub warming: u64,
    pub warming_day: u64,
    /// Earned on this seat, not yet claimed.
    pub accrued: u64,
}

#[account(zero_copy)]
pub struct Board {
    pub seats: [Seat; MAX_SEATS],
    pub filled: u8,
    pub _pad: [u8; 7],
}

#[account]
#[derive(InitSpace)]
pub struct Staker {
    pub owner: Pubkey,
    pub active: u64,
    pub warming: u64,
    pub warming_day: u64,
    /// Earned on seats this staker has lost, not yet claimed.
    pub claimable: u64,
    /// Board seat index, or NO_SEAT.
    pub seat: u8,
    pub bump: u8,
}

/* ───────────────────────── Events and errors ───────────────────────── */

#[event]
pub struct Staked {
    pub owner: Pubkey,
    pub amount: u64,
    pub warming: u64,
    pub active: u64,
}

#[event]
pub struct Unstaked {
    pub owner: Pubkey,
    pub amount: u64,
    pub warming: u64,
    pub active: u64,
}

#[event]
pub struct SeatTaken {
    pub seat: u8,
    pub owner: Pubkey,
    pub active: u64,
}

#[event]
pub struct SeatLost {
    pub seat: u8,
    pub owner: Pubkey,
}

#[event]
pub struct Distributed {
    pub day: u64,
    pub pot: u64,
    pub paid: u64,
    pub seats: u8,
    pub total_active: u64,
}

#[event]
pub struct Claimed {
    pub owner: Pubkey,
    pub amount: u64,
}

#[error_code]
pub enum StakeError {
    #[msg("Only the configured authority can do this.")]
    Unauthorized,
    #[msg("Only the proposed admin can accept.")]
    NotPendingAdmin,
    #[msg("Staking is paused.")]
    Paused,
    #[msg("Amount must be above zero.")]
    ZeroAmount,
    #[msg("That is more than is staked.")]
    NotEnoughStaked,
    #[msg("Already on the board.")]
    AlreadySeated,
    #[msg("Active stake must be above the smallest seat's.")]
    NotEnoughStake,
    #[msg("The bumped staker must hold the smallest seat.")]
    WrongBumpedStaker,
    #[msg("That day has not ended yet.")]
    DayNotOver,
    #[msg("Nothing to claim.")]
    NothingToClaim,
    #[msg("Stake, rewards or seats remain.")]
    NotEmpty,
    #[msg("Wrong mint or token program.")]
    WrongMint,
    #[msg("Board and staker records disagree.")]
    BoardCorrupt,
    #[msg("Board size must be 1 to 150 seats.")]
    BadBoardSize,
    #[msg("Payout hour must be 0 to 23 UTC.")]
    BadPayoutHour,
    #[msg("The payout time can only change after both the old and the new payout time today.")]
    PayoutHourNotNow,
    #[msg("The board is not over its size.")]
    BoardNotOverSize,
    #[msg("Trim the board to its size before paying out.")]
    BoardOverSize,
    #[msg("Arithmetic overflow.")]
    Overflow,
}
