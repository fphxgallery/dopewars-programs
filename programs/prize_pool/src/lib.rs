//! Prize pool rounds for Street Desk ranked runs. See docs/solana.md.
//!
//! Pools run in numbered rounds of an admin-set length (1h, 3h, 6h, 12h or
//! 24h), aligned to UTC clock boundaries; a round only opens after the
//! previous one has closed. Players pay a fixed token fee per entry until the
//! last sixth of the round. After it closes the settler key pays the top three
//! entries (35/30/25%, ties split), burns 4%, sends 5% to the staking reward
//! vault and the rest to treasury. Until a staking vault is set, the 5% is
//! burned too (9% in all).
//! With fewer than three distinct wallets, or if a pool sits unsettled for 7
//! days, anyone can refund entries; the settler can refund any closed,
//! unsettled pool at once.
//! Once a pool is final, anyone can close its entries, tickets and vault so the
//! rent goes back to whoever paid it: each entry's and ticket's owner, and the
//! round's opener for the vault. A round that closed with no entries at all is
//! closed the same way, so it never holds the open-pool count up. Once all of
//! those are gone the pool record itself closes, its rent to the opener too.

use anchor_lang::prelude::*;
use anchor_spl::token_interface::{self, Burn, CloseAccount, Mint, TokenAccount, TokenInterface, TransferChecked};

declare_id!("4NRrU96oDxZNtLYMDSWB9YMQCDRMP8RiSsm52QZRJXMx");

// Contact and source details that wallets and explorers read from the program itself.
#[cfg(not(feature = "no-entrypoint"))]
solana_security_txt::security_txt! {
    name: "DopeWarsOnSOL prize pool",
    project_url: "https://dopewarsonsol.com",
    contacts: "link:https://t.me/dopewarsonsol,link:https://dopewarsonsol.com",
    policy: "https://github.com/fphxgallery/dopewars-programs/blob/main/SECURITY.md",
    preferred_languages: "en",
    source_code: "https://github.com/fphxgallery/dopewars-programs"
}

pub const DAY: i64 = 86_400;
/// Allowed round lengths in seconds.
pub const POOL_LENGTHS: [i64; 5] = [3_600, 3 * 3_600, 6 * 3_600, 12 * 3_600, DAY];
/// Entries close this many seconds before every round ends, whatever its length.
pub const ENTRY_CUTOFF: i64 = 10 * 60;
pub const ESCAPE_AFTER: i64 = 7 * DAY;
pub const MIN_WALLETS: u32 = 3;
pub const PRIZE_BPS: [u64; 3] = [3_500, 3_000, 2_500];
/// Burned when the pool has a staking vault.
pub const BURN_BPS: u64 = 400;
/// Sent to the staking reward vault.
pub const STAKE_BPS: u64 = 500;
/// Burned when no staking vault is set: the staking share is burned too.
pub const BURN_BPS_NO_STAKING: u64 = BURN_BPS + STAKE_BPS;
pub const BPS: u64 = 10_000;

pub const CONFIG_SEED: &[u8] = b"config_v2";
pub const POOL_SEED: &[u8] = b"pool";
pub const VAULT_SEED: &[u8] = b"vault";
pub const TICKET_SEED: &[u8] = b"ticket";
pub const ENTRY_SEED: &[u8] = b"entry";

fn bps(total: u64, bps: u64) -> u64 {
    (total as u128 * bps as u128 / BPS as u128) as u64
}

/// Splits the prize places across tie groups given in rank order. A group of
/// size g starting at place p shares the prizes of places p..p+g that are
/// inside the top three. Every group must start inside the top three and the
/// groups together must cover all three places.
pub fn winner_amounts(total: u64, groups: &[u8]) -> Result<Vec<u64>> {
    require!(!groups.is_empty(), PoolError::BadGroups);
    let mut out = Vec::new();
    let mut place = 0usize;
    for &g in groups {
        require!(g > 0, PoolError::BadGroups);
        require!(place < PRIZE_BPS.len(), PoolError::BadGroups);
        let g = g as usize;
        let end = (place + g).min(PRIZE_BPS.len());
        let share: u64 = PRIZE_BPS[place..end].iter().map(|b| bps(total, *b)).sum();
        out.extend(std::iter::repeat(share / g as u64).take(g));
        place += g;
    }
    require!(place >= PRIZE_BPS.len(), PoolError::BadGroups);
    Ok(out)
}

/// (burn, staking) basis points for a pool. An unset staking vault
/// (`Pubkey::default()`) burns the staking share instead.
pub fn burn_and_stake_bps(stake_vault: &Pubkey) -> (u64, u64) {
    if *stake_vault == Pubkey::default() {
        (BURN_BPS_NO_STAKING, 0)
    } else {
        (BURN_BPS, STAKE_BPS)
    }
}

/// Start, close and entry cutoff of the round a pool would get if opened at `now`.
pub fn round_times(now: i64, length: i64) -> (i64, i64, i64) {
    let start = now - now.rem_euclid(length);
    let closes_at = start + length;
    (start, closes_at, closes_at - ENTRY_CUTOFF)
}

#[program]
pub mod prize_pool {
    use super::*;

    /// One-time setup. Only the program's upgrade authority can call it, so
    /// nobody can front-run initialization after deploy.
    pub fn initialize_config(ctx: Context<InitializeConfig>, settler: Pubkey, entry_fee: u64, treasury: Pubkey, pool_length: i64) -> Result<()> {
        require!(entry_fee > 0, PoolError::InvalidFee);
        require!(POOL_LENGTHS.contains(&pool_length), PoolError::BadPoolLength);
        let c = &mut ctx.accounts.config;
        c.admin = ctx.accounts.admin.key();
        c.settler = settler;
        c.mint = ctx.accounts.mint.key();
        c.token_program = ctx.accounts.token_program.key();
        c.treasury = treasury;
        c.stake_vault = Pubkey::default();
        c.entry_fee = entry_fee;
        c.pool_length = pool_length;
        c.pending_admin = None;
        c.last_round = 0;
        c.last_closes_at = 0;
        c.open_pools = 0;
        c.paused = false;
        c.bump = ctx.bumps.config;
        Ok(())
    }

    /// Admin changes. Fee, treasury and round length apply to rounds opened
    /// afterwards; each pool keeps the values it opened with. A new admin is
    /// only proposed here and takes over once they call `accept_admin`.
    pub fn update_config(ctx: Context<AdminOnly>, update: ConfigUpdate) -> Result<()> {
        let c = &mut ctx.accounts.config;
        if let Some(fee) = update.entry_fee {
            require!(fee > 0, PoolError::InvalidFee);
            c.entry_fee = fee;
        }
        if let Some(t) = update.treasury {
            c.treasury = t;
        }
        if let Some(s) = update.settler {
            c.settler = s;
        }
        if let Some(p) = update.paused {
            c.paused = p;
        }
        if let Some(len) = update.pool_length {
            require!(POOL_LENGTHS.contains(&len), PoolError::BadPoolLength);
            c.pool_length = len;
        }
        if let Some(a) = update.new_admin {
            c.pending_admin = Some(a);
        }
        Ok(())
    }

    /// The proposed admin signs to take over. Two steps, so a mistyped
    /// address can never lock the program's settings.
    pub fn accept_admin(ctx: Context<AcceptAdmin>) -> Result<()> {
        let c = &mut ctx.accounts.config;
        require!(c.pending_admin == Some(ctx.accounts.new_admin.key()), PoolError::NotPendingAdmin);
        c.admin = ctx.accounts.new_admin.key();
        c.pending_admin = None;
        Ok(())
    }

    /// Switch the game token. Only allowed while no pool holds funds.
    pub fn set_mint(ctx: Context<SetMint>) -> Result<()> {
        let c = &mut ctx.accounts.config;
        require!(c.open_pools == 0, PoolError::PoolsStillOpen);
        c.mint = ctx.accounts.mint.key();
        c.token_program = ctx.accounts.token_program.key();
        // The staking vault holds the old token; burn the share until a new one is set.
        c.stake_vault = Pubkey::default();
        Ok(())
    }

    /// Points rounds opened from now on at the staking reward vault, a token
    /// account of the play token. Passing none unsets it, and the staking
    /// share is burned instead. Taking the account (not just an address)
    /// means a typo cannot leave every later round unable to settle.
    pub fn set_stake_vault(ctx: Context<SetStakeVault>) -> Result<()> {
        let vault = ctx.accounts.stake_token.as_ref().map(|t| t.key()).unwrap_or_default();
        ctx.accounts.config.stake_vault = vault;
        emit!(StakeVaultSet { stake_vault: vault });
        Ok(())
    }

    /// Opens the next round and its vault. Anyone can call it, normally the
    /// first entrant's transaction. The round must be the next number and the
    /// previous round must have closed, so rounds never overlap.
    pub fn open_pool(ctx: Context<OpenPool>, round: u64) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let config = &mut ctx.accounts.config;
        require!(!config.paused, PoolError::Paused);
        require!(round == config.last_round + 1, PoolError::WrongRound);
        require!(now >= config.last_closes_at, PoolError::PreviousPoolOpen);
        let length = config.pool_length;
        let (start, closes_at, entries_close_at) = round_times(now, length);
        require!(now < entries_close_at, PoolError::EntriesClosed);

        let pool = &mut ctx.accounts.pool;
        pool.round = round;
        pool.start = start;
        pool.length = length;
        pool.mint = config.mint;
        pool.treasury = config.treasury;
        pool.stake_vault = config.stake_vault;
        pool.entry_fee = config.entry_fee;
        pool.entries_close_at = entries_close_at;
        pool.closes_at = closes_at;
        pool.entries = 0;
        pool.wallets = 0;
        pool.refunded = 0;
        pool.status = PoolStatus::Open;
        pool.opener = ctx.accounts.payer.key();
        pool.bump = ctx.bumps.pool;
        pool.vault_bump = ctx.bumps.vault;
        config.last_round = round;
        config.last_closes_at = closes_at;
        config.open_pools = config.open_pools.checked_add(1).ok_or(PoolError::Overflow)?;
        emit!(PoolOpened { round, start, closes_at, entry_fee: pool.entry_fee });
        Ok(())
    }

    /// Pays the entry fee into today's vault and records one ranked entry.
    /// `index` must equal the pool's current entry count.
    pub fn enter(ctx: Context<Enter>, round: u64, index: u32) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        require!(!ctx.accounts.config.paused, PoolError::Paused);
        let pool = &mut ctx.accounts.pool;
        require!(pool.status == PoolStatus::Open, PoolError::NotOpen);
        require!(now < pool.entries_close_at, PoolError::EntriesClosed);
        require!(index == pool.entries, PoolError::StaleIndex);

        token_interface::transfer_checked(
            CpiContext::new(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.player_token.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.vault.to_account_info(),
                    authority: ctx.accounts.player.to_account_info(),
                },
            ),
            pool.entry_fee,
            ctx.accounts.mint.decimals,
        )?;

        let ticket = &mut ctx.accounts.ticket;
        if ticket.entries == 0 {
            ticket.pool = pool.key();
            ticket.owner = ctx.accounts.player.key();
            ticket.bump = ctx.bumps.ticket;
            pool.wallets = pool.wallets.checked_add(1).ok_or(PoolError::Overflow)?;
        }
        ticket.entries = ticket.entries.checked_add(1).ok_or(PoolError::Overflow)?;

        let entry = &mut ctx.accounts.entry;
        entry.pool = pool.key();
        entry.owner = ctx.accounts.player.key();
        entry.index = index;
        entry.bump = ctx.bumps.entry;
        pool.entries = pool.entries.checked_add(1).ok_or(PoolError::Overflow)?;

        emit!(Entered { round, index, owner: entry.owner });
        Ok(())
    }

    /// Pays the winners in one transaction. `remaining_accounts` holds, in
    /// rank order, pairs of (Entry account, the entry owner's token account).
    /// `groups` gives tie group sizes in rank order, e.g. [2, 1] means two
    /// tied for 1st and one in 3rd.
    pub fn settle<'info>(ctx: Context<'info, Settle<'info>>, round: u64, groups: Vec<u8>) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let pool = &ctx.accounts.pool;
        require!(pool.status == PoolStatus::Open, PoolError::NotOpen);
        require!(now >= pool.closes_at, PoolError::PoolStillRunning);
        require!(pool.wallets >= MIN_WALLETS, PoolError::NotEnoughWallets);

        let total = ctx.accounts.vault.amount;
        let amounts = winner_amounts(total, &groups)?;
        let rest = ctx.remaining_accounts;
        require!(rest.len() == amounts.len() * 2, PoolError::BadWinners);

        let pool_key = pool.key();
        let round_bytes = round.to_le_bytes();
        let seeds: &[&[u8]] = &[POOL_SEED, &round_bytes, &[pool.bump]];
        let signer = &[seeds];
        let token_program = ctx.accounts.token_program.key();
        let decimals = ctx.accounts.mint.decimals;

        let mut seen: Vec<u32> = Vec::with_capacity(amounts.len());
        let mut paid: u64 = 0;
        for (i, amount) in amounts.iter().enumerate() {
            let entry_ai = &rest[2 * i];
            let dest_ai = &rest[2 * i + 1];

            require_keys_eq!(*entry_ai.owner, crate::ID, PoolError::BadWinners);
            let entry = Entry::try_deserialize(&mut &entry_ai.try_borrow_data()?[..])?;
            require_keys_eq!(entry.pool, pool_key, PoolError::BadWinners);
            require!(!seen.contains(&entry.index), PoolError::DuplicateWinner);
            seen.push(entry.index);

            require_keys_eq!(*dest_ai.owner, token_program, PoolError::BadWinners);
            let dest = TokenAccount::try_deserialize(&mut &dest_ai.try_borrow_data()?[..])?;
            require_keys_eq!(dest.mint, pool.mint, PoolError::BadWinners);
            require_keys_eq!(dest.owner, entry.owner, PoolError::BadWinners);

            if *amount > 0 {
                token_interface::transfer_checked(
                    CpiContext::new_with_signer(
                        token_program,
                        TransferChecked {
                            from: ctx.accounts.vault.to_account_info(),
                            mint: ctx.accounts.mint.to_account_info(),
                            to: dest_ai.clone(),
                            authority: ctx.accounts.pool.to_account_info(),
                        },
                        signer,
                    ),
                    *amount,
                    decimals,
                )?;
            }
            paid += amount;
        }

        let (burn_bps, stake_bps) = burn_and_stake_bps(&pool.stake_vault);
        let burn = bps(total, burn_bps);
        let staked = bps(total, stake_bps);
        let treasury = total - paid - burn - staked;
        if burn > 0 {
            token_interface::burn(
                CpiContext::new_with_signer(
                    token_program,
                    Burn {
                        mint: ctx.accounts.mint.to_account_info(),
                        from: ctx.accounts.vault.to_account_info(),
                        authority: ctx.accounts.pool.to_account_info(),
                    },
                    signer,
                ),
                burn,
            )?;
        }
        if staked > 0 {
            // Checked against the pool's snapshot by the account constraint;
            // a pool with a staking vault cannot settle without it.
            let stake_token = ctx.accounts.stake_token.as_ref().ok_or(PoolError::WrongStakeVault)?;
            token_interface::transfer_checked(
                CpiContext::new_with_signer(
                    token_program,
                    TransferChecked {
                        from: ctx.accounts.vault.to_account_info(),
                        mint: ctx.accounts.mint.to_account_info(),
                        to: stake_token.to_account_info(),
                        authority: ctx.accounts.pool.to_account_info(),
                    },
                    signer,
                ),
                staked,
                decimals,
            )?;
        }
        if treasury > 0 {
            token_interface::transfer_checked(
                CpiContext::new_with_signer(
                    token_program,
                    TransferChecked {
                        from: ctx.accounts.vault.to_account_info(),
                        mint: ctx.accounts.mint.to_account_info(),
                        to: ctx.accounts.treasury_token.to_account_info(),
                        authority: ctx.accounts.pool.to_account_info(),
                    },
                    signer,
                ),
                treasury,
                decimals,
            )?;
        }

        ctx.accounts.pool.status = PoolStatus::Settled;
        let config = &mut ctx.accounts.config;
        config.open_pools = config.open_pools.saturating_sub(1);
        emit!(Settled { round, total, paid, burned: burn, staked, treasury });
        Ok(())
    }

    /// Returns one entry's fee to its owner and closes the entry. Anyone can
    /// call it once the pool has closed with fewer than three wallets, or
    /// when a pool is still unsettled 7 days after closing. The settler, who
    /// already decides the winners, can refund any closed, unsettled pool at
    /// once: a round where fewer than three runs can place gets its fees back
    /// right away instead of after the 7-day escape hatch.
    pub fn refund(ctx: Context<Refund>, _round: u64, _index: u32) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let by_settler = ctx.accounts.caller.key() == ctx.accounts.config.settler;
        let pool = &mut ctx.accounts.pool;
        require!(now >= pool.closes_at, PoolError::PoolStillRunning);
        require!(
            pool.status == PoolStatus::Open || pool.status == PoolStatus::Refunding,
            PoolError::NotRefundable
        );
        let stuck = now >= pool.closes_at + ESCAPE_AFTER;
        require!(pool.wallets < MIN_WALLETS || stuck || by_settler, PoolError::NotRefundable);
        pool.status = PoolStatus::Refunding;

        let round_bytes = pool.round.to_le_bytes();
        let seeds: &[&[u8]] = &[POOL_SEED, &round_bytes, &[pool.bump]];
        token_interface::transfer_checked(
            CpiContext::new_with_signer(
                ctx.accounts.token_program.key(),
                TransferChecked {
                    from: ctx.accounts.vault.to_account_info(),
                    mint: ctx.accounts.mint.to_account_info(),
                    to: ctx.accounts.owner_token.to_account_info(),
                    authority: pool.to_account_info(),
                },
                &[seeds],
            ),
            pool.entry_fee,
            ctx.accounts.mint.decimals,
        )?;

        pool.refunded = pool.refunded.checked_add(1).ok_or(PoolError::Overflow)?;
        if pool.refunded == pool.entries {
            pool.status = PoolStatus::Refunded;
            let config = &mut ctx.accounts.config;
            config.open_pools = config.open_pools.saturating_sub(1);
        }
        emit!(Refunded { round: pool.round, index: ctx.accounts.entry.index, owner: ctx.accounts.entry.owner });
        Ok(())
    }

    /// Returns a settled round's entry rent to its owner. (Refunds already
    /// close their entries.) Anyone can call it. A settled round never refunds,
    /// so its `refunded` counts the entries closed here instead: in any final
    /// round, `refunded == entries` means every entry is closed.
    pub fn close_entry(ctx: Context<CloseEntry>, _round: u64, _index: u32) -> Result<()> {
        let pool = &mut ctx.accounts.pool;
        require!(pool.status == PoolStatus::Settled, PoolError::NotFinal);
        pool.refunded = pool.refunded.checked_add(1).ok_or(PoolError::Overflow)?;
        Ok(())
    }

    /// Returns a final round's ticket rent to its owner. Anyone can call it.
    /// `wallets` only matters before a round is final, so from here it counts
    /// the tickets still open.
    pub fn close_ticket(ctx: Context<CloseTicket>, _round: u64) -> Result<()> {
        let pool = &mut ctx.accounts.pool;
        require!(pool.status == PoolStatus::Settled || pool.status == PoolStatus::Refunded, PoolError::NotFinal);
        pool.wallets = pool.wallets.checked_sub(1).ok_or(PoolError::Overflow)?;
        Ok(())
    }

    /// Closes a final round's pool record once its entries, tickets and vault
    /// are all closed, and returns its rent to the round's opener. Anyone can
    /// call it. The round can't be opened again: `open_pool` only takes the
    /// round after `last_round`. Rounds whose entries or tickets closed before
    /// these counters existed never qualify and keep their record.
    pub fn close_pool(ctx: Context<ClosePool>, round: u64) -> Result<()> {
        let pool = &ctx.accounts.pool;
        require!(pool.status == PoolStatus::Settled || pool.status == PoolStatus::Refunded, PoolError::NotFinal);
        // The pool signs for the vault, so the vault must be gone first: one
        // still holding tokens would be stranded. A closed account has no data;
        // lamports sent to the address afterwards don't count.
        require!(ctx.accounts.vault.data_is_empty(), PoolError::StillInUse);
        require!(pool.wallets == 0 && pool.refunded == pool.entries, PoolError::StillInUse);
        emit!(PoolRecordClosed { round });
        Ok(())
    }

    /// Closes a final round's empty vault and returns its rent to the round's
    /// opener. Anyone can call it. A round that ended with no entries at all is
    /// final here too: nothing could settle or refund it, so without this it
    /// would count as open forever and block `set_mint`.
    pub fn close_vault(ctx: Context<CloseVault>, _round: u64) -> Result<()> {
        let now = Clock::get()?.unix_timestamp;
        let pool = &mut ctx.accounts.pool;
        let emptied = pool.status == PoolStatus::Open && pool.entries == 0 && now >= pool.closes_at;
        if emptied {
            pool.status = PoolStatus::Refunded;
            let config = &mut ctx.accounts.config;
            config.open_pools = config.open_pools.saturating_sub(1);
            emit!(PoolClosed { round: pool.round });
        }
        let status = ctx.accounts.pool.status;
        require!(status == PoolStatus::Settled || status == PoolStatus::Refunded, PoolError::NotFinal);
        if ctx.accounts.vault.amount > 0 {
            // Tokens sent to an empty round's vault must not keep it open, so the
            // round is still closed; only the vault (and its rent) stays.
            require!(emptied, PoolError::VaultNotEmpty);
            return Ok(());
        }
        close_vault_account(
            &ctx.accounts.token_program,
            &ctx.accounts.vault,
            &ctx.accounts.opener,
            &ctx.accounts.pool,
        )?;
        Ok(())
    }
}

/// Closes a pool's (empty) vault token account, rent to `opener`, signed by the pool.
fn close_vault_account<'info>(
    token_program: &Interface<'info, TokenInterface>,
    vault: &InterfaceAccount<'info, TokenAccount>,
    opener: &UncheckedAccount<'info>,
    pool: &Account<'info, Pool>,
) -> Result<()> {
    let round_bytes = pool.round.to_le_bytes();
    let seeds: &[&[u8]] = &[POOL_SEED, &round_bytes, &[pool.bump]];
    token_interface::close_account(CpiContext::new_with_signer(
        token_program.key(),
        CloseAccount { account: vault.to_account_info(), destination: opener.to_account_info(), authority: pool.to_account_info() },
        &[seeds],
    ))
}

/* ───────────────────────── Accounts ───────────────────────── */

#[derive(Accounts)]
pub struct InitializeConfig<'info> {
    #[account(mut)]
    pub admin: Signer<'info>,
    #[account(init, payer = admin, space = 8 + Config::INIT_SPACE, seeds = [CONFIG_SEED], bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
    #[account(constraint = program.programdata_address()? == Some(program_data.key()) @ PoolError::Unauthorized)]
    pub program: Program<'info, crate::program::PrizePool>,
    #[account(constraint = program_data.upgrade_authority_address == Some(admin.key()) @ PoolError::Unauthorized)]
    pub program_data: Account<'info, ProgramData>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct AdminOnly<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ PoolError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
}

#[derive(Accounts)]
pub struct AcceptAdmin<'info> {
    pub new_admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
}

#[derive(Accounts)]
pub struct SetMint<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ PoolError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
    #[account(mint::token_program = token_program)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
pub struct SetStakeVault<'info> {
    pub admin: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = admin @ PoolError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
    #[account(
        constraint = stake_token.mint == config.mint @ PoolError::WrongStakeVault,
        constraint = *stake_token.to_account_info().owner == config.token_program @ PoolError::WrongStakeVault,
    )]
    pub stake_token: Option<Box<InterfaceAccount<'info, TokenAccount>>>,
}

#[derive(Accounts)]
#[instruction(round: u64)]
pub struct OpenPool<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(init, payer = payer, space = 8 + Pool::INIT_SPACE, seeds = [POOL_SEED, &round.to_le_bytes()], bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(
        init,
        payer = payer,
        seeds = [VAULT_SEED, pool.key().as_ref()],
        bump,
        token::mint = mint,
        token::authority = pool,
        token::token_program = token_program,
    )]
    pub vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = config.mint @ PoolError::WrongMint)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(address = config.token_program @ PoolError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(round: u64, index: u32)]
pub struct Enter<'info> {
    #[account(mut)]
    pub player: Signer<'info>,
    #[account(seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [POOL_SEED, &round.to_le_bytes()], bump = pool.bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, seeds = [VAULT_SEED, pool.key().as_ref()], bump = pool.vault_bump)]
    pub vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = pool.mint @ PoolError::WrongMint)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        mut,
        token::mint = mint,
        token::authority = player,
        token::token_program = token_program,
    )]
    pub player_token: Box<InterfaceAccount<'info, TokenAccount>>,
    // Never closed, so init_if_needed cannot be used to reset it.
    #[account(
        init_if_needed,
        payer = player,
        space = 8 + Ticket::INIT_SPACE,
        seeds = [TICKET_SEED, pool.key().as_ref(), player.key().as_ref()],
        bump,
    )]
    pub ticket: Box<Account<'info, Ticket>>,
    #[account(
        init,
        payer = player,
        space = 8 + Entry::INIT_SPACE,
        seeds = [ENTRY_SEED, pool.key().as_ref(), &index.to_le_bytes()],
        bump,
    )]
    pub entry: Box<Account<'info, Entry>>,
    #[account(address = config.token_program @ PoolError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(round: u64)]
pub struct Settle<'info> {
    pub settler: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump, has_one = settler @ PoolError::Unauthorized)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [POOL_SEED, &round.to_le_bytes()], bump = pool.bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, seeds = [VAULT_SEED, pool.key().as_ref()], bump = pool.vault_bump)]
    pub vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = pool.mint @ PoolError::WrongMint)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        mut,
        token::mint = mint,
        token::token_program = token_program,
        constraint = treasury_token.owner == pool.treasury @ PoolError::WrongTreasury,
        constraint = treasury_token.key() != vault.key() @ PoolError::WrongTreasury,
    )]
    pub treasury_token: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = pool.mint_token_program(&config) @ PoolError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
    /// The staking reward vault this pool snapshotted. Pass none when the
    /// pool has no staking vault.
    #[account(
        mut,
        address = pool.stake_vault @ PoolError::WrongStakeVault,
        token::mint = mint,
        token::token_program = token_program,
        constraint = stake_token.key() != vault.key() @ PoolError::WrongStakeVault,
    )]
    pub stake_token: Option<Box<InterfaceAccount<'info, TokenAccount>>>,
}

#[derive(Accounts)]
#[instruction(round: u64, index: u32)]
pub struct Refund<'info> {
    pub caller: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [POOL_SEED, &round.to_le_bytes()], bump = pool.bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(
        mut,
        seeds = [ENTRY_SEED, pool.key().as_ref(), &index.to_le_bytes()],
        bump = entry.bump,
        has_one = owner @ PoolError::BadWinners,
        close = owner,
    )]
    pub entry: Box<Account<'info, Entry>>,
    /// CHECK: receives the closed entry's rent; checked by `has_one = owner`.
    #[account(mut)]
    pub owner: UncheckedAccount<'info>,
    #[account(
        mut,
        token::mint = mint,
        token::authority = owner,
        token::token_program = token_program,
    )]
    pub owner_token: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [VAULT_SEED, pool.key().as_ref()], bump = pool.vault_bump)]
    pub vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = pool.mint @ PoolError::WrongMint)]
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(address = pool.mint_token_program(&config) @ PoolError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
#[instruction(round: u64, index: u32)]
pub struct CloseEntry<'info> {
    pub caller: Signer<'info>,
    #[account(mut, seeds = [POOL_SEED, &round.to_le_bytes()], bump = pool.bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(
        mut,
        seeds = [ENTRY_SEED, pool.key().as_ref(), &index.to_le_bytes()],
        bump = entry.bump,
        has_one = owner @ PoolError::BadWinners,
        close = owner,
    )]
    pub entry: Box<Account<'info, Entry>>,
    /// CHECK: receives the entry's rent; checked by `has_one = owner`.
    #[account(mut)]
    pub owner: UncheckedAccount<'info>,
}

#[derive(Accounts)]
#[instruction(round: u64)]
pub struct CloseTicket<'info> {
    pub caller: Signer<'info>,
    #[account(mut, seeds = [POOL_SEED, &round.to_le_bytes()], bump = pool.bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(
        mut,
        seeds = [TICKET_SEED, pool.key().as_ref(), owner.key().as_ref()],
        bump = ticket.bump,
        has_one = owner @ PoolError::BadWinners,
        close = owner,
    )]
    pub ticket: Box<Account<'info, Ticket>>,
    /// CHECK: receives the ticket's rent; checked by `has_one = owner`.
    #[account(mut)]
    pub owner: UncheckedAccount<'info>,
}

#[derive(Accounts)]
#[instruction(round: u64)]
pub struct CloseVault<'info> {
    pub caller: Signer<'info>,
    #[account(mut, seeds = [CONFIG_SEED], bump = config.bump)]
    pub config: Box<Account<'info, Config>>,
    #[account(mut, seeds = [POOL_SEED, &round.to_le_bytes()], bump = pool.bump)]
    pub pool: Box<Account<'info, Pool>>,
    #[account(mut, seeds = [VAULT_SEED, pool.key().as_ref()], bump = pool.vault_bump)]
    pub vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: receives the vault's rent; must be the round's opener.
    #[account(mut, address = pool.opener @ PoolError::WrongOpener)]
    pub opener: UncheckedAccount<'info>,
    #[account(address = pool.mint_token_program(&config) @ PoolError::WrongMint)]
    pub token_program: Interface<'info, TokenInterface>,
}

#[derive(Accounts)]
#[instruction(round: u64)]
pub struct ClosePool<'info> {
    pub caller: Signer<'info>,
    #[account(mut, seeds = [POOL_SEED, &round.to_le_bytes()], bump = pool.bump, close = opener)]
    pub pool: Box<Account<'info, Pool>>,
    /// CHECK: only checked to be closed (no data); the address is the pool's vault.
    #[account(seeds = [VAULT_SEED, pool.key().as_ref()], bump = pool.vault_bump)]
    pub vault: UncheckedAccount<'info>,
    /// CHECK: receives the pool's rent; must be the round's opener.
    #[account(mut, address = pool.opener @ PoolError::WrongOpener)]
    pub opener: UncheckedAccount<'info>,
}

/* ───────────────────────── State ───────────────────────── */

#[account]
#[derive(InitSpace)]
pub struct Config {
    pub admin: Pubkey,
    pub pending_admin: Option<Pubkey>,
    pub settler: Pubkey,
    pub mint: Pubkey,
    pub token_program: Pubkey,
    pub treasury: Pubkey,
    /// Staking reward token account; `Pubkey::default()` when unset.
    pub stake_vault: Pubkey,
    pub entry_fee: u64,
    pub pool_length: i64,
    pub last_round: u64,
    pub last_closes_at: i64,
    pub open_pools: u32,
    pub paused: bool,
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, PartialEq, Eq, InitSpace, Debug)]
pub enum PoolStatus {
    Open,
    Settled,
    Refunding,
    Refunded,
}

#[account]
#[derive(InitSpace)]
pub struct Pool {
    pub round: u64,
    pub start: i64,
    pub length: i64,
    pub mint: Pubkey,
    pub treasury: Pubkey,
    pub stake_vault: Pubkey,
    pub entry_fee: u64,
    pub entries_close_at: i64,
    pub closes_at: i64,
    pub entries: u32,
    pub wallets: u32,
    pub refunded: u32,
    pub status: PoolStatus,
    pub bump: u8,
    pub vault_bump: u8,
    /// Paid the pool's and vault's rent; gets the vault's back when it closes.
    pub opener: Pubkey,
}

impl Pool {
    /// The mint cannot change while a pool is open, so the config's token
    /// program is the one this pool's mint belongs to.
    pub fn mint_token_program(&self, config: &Config) -> Pubkey {
        config.token_program
    }
}

#[account]
#[derive(InitSpace)]
pub struct Ticket {
    pub pool: Pubkey,
    pub owner: Pubkey,
    pub entries: u32,
    pub bump: u8,
}

#[account]
#[derive(InitSpace)]
pub struct Entry {
    pub pool: Pubkey,
    pub owner: Pubkey,
    pub index: u32,
    pub bump: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Default)]
pub struct ConfigUpdate {
    pub entry_fee: Option<u64>,
    pub treasury: Option<Pubkey>,
    pub settler: Option<Pubkey>,
    pub paused: Option<bool>,
    pub pool_length: Option<i64>,
    /// Proposes a new admin; they take over by calling `accept_admin`.
    pub new_admin: Option<Pubkey>,
}

/* ───────────────────────── Events and errors ───────────────────────── */

#[event]
pub struct PoolOpened {
    pub round: u64,
    pub start: i64,
    pub closes_at: i64,
    pub entry_fee: u64,
}

#[event]
pub struct Entered {
    pub round: u64,
    pub index: u32,
    pub owner: Pubkey,
}

#[event]
pub struct Settled {
    pub round: u64,
    pub total: u64,
    pub paid: u64,
    pub burned: u64,
    pub staked: u64,
    pub treasury: u64,
}

#[event]
pub struct StakeVaultSet {
    pub stake_vault: Pubkey,
}

#[event]
pub struct PoolClosed {
    pub round: u64,
}

#[event]
pub struct PoolRecordClosed {
    pub round: u64,
}

#[event]
pub struct Refunded {
    pub round: u64,
    pub index: u32,
    pub owner: Pubkey,
}

#[error_code]
pub enum PoolError {
    #[msg("Only the configured authority can do this.")]
    Unauthorized,
    #[msg("Entry fee must be above zero.")]
    InvalidFee,
    #[msg("The game is paused.")]
    Paused,
    #[msg("That is not the next round.")]
    WrongRound,
    #[msg("The previous round has not closed yet.")]
    PreviousPoolOpen,
    #[msg("Round length must be 1, 3, 6, 12 or 24 hours.")]
    BadPoolLength,
    #[msg("Only the proposed admin can accept.")]
    NotPendingAdmin,
    #[msg("Entries for this pool are closed.")]
    EntriesClosed,
    #[msg("This pool is not open.")]
    NotOpen,
    #[msg("Entry index is stale; refresh and retry.")]
    StaleIndex,
    #[msg("The pool has not closed yet.")]
    PoolStillRunning,
    #[msg("Fewer than three wallets entered; refund instead.")]
    NotEnoughWallets,
    #[msg("Tie groups must start inside the top three and cover all three places.")]
    BadGroups,
    #[msg("Winner accounts do not match this pool's entries.")]
    BadWinners,
    #[msg("The same entry is listed twice.")]
    DuplicateWinner,
    #[msg("This pool cannot be refunded.")]
    NotRefundable,
    #[msg("Wrong mint or token program.")]
    WrongMint,
    #[msg("Treasury token account does not belong to the treasury.")]
    WrongTreasury,
    #[msg("Staking token account does not match this pool's staking vault.")]
    WrongStakeVault,
    #[msg("A pool is still open; settle or refund it first.")]
    PoolsStillOpen,
    #[msg("Arithmetic overflow.")]
    Overflow,
    #[msg("This pool is not settled or refunded yet.")]
    NotFinal,
    #[msg("The vault still holds tokens.")]
    VaultNotEmpty,
    #[msg("Rent must go back to the round's opener.")]
    WrongOpener,
    #[msg("Close the round's entries, tickets and vault first.")]
    StillInUse,
}
