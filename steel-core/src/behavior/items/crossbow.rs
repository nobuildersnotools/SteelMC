//! Crossbow item behavior: charging from inventory ammo, storing the loaded
//! projectiles in `charged_projectiles`, and firing them on the next use.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use glam::{DVec3, Quat};
use steel_macros::item_behavior;
use steel_protocol::packets::game::SoundSource;
use steel_registry::data_components::ChargedProjectiles;
use steel_registry::data_components::vanilla_components::CHARGED_PROJECTILES;
use steel_registry::enchantment_effect::CrossbowChargingSounds;
use steel_registry::item_stack::ItemStack;
use steel_registry::sound_event::SoundEventRef;
use steel_registry::stat::vanilla_stat_types;
use steel_registry::vanilla_item_tags::ItemTag;
use steel_registry::{ItemStackTemplate, sound_events, vanilla_entities, vanilla_items};
use steel_utils::TICKS_PER_SECOND;
use steel_utils::types::InteractionHand;

use crate::behavior::item::{ItemBehavior, ProjectileWeaponItem};
use crate::behavior::{InteractionResult, ItemUseAnimation, UseItemContext};
use crate::enchantment_helper;
use crate::entity::entities::FireworkRocketEntity;
use crate::entity::projectile::Projectile;
use crate::entity::{Entity as _, LivingEntity, LivingEntityRef, SharedEntity, next_entity_id};
use crate::player::Player;
use crate::world::World;

/// Seconds a crossbow takes to load without Quick Charge.
const MAX_CHARGE_DURATION: f32 = 1.25;

const DEFAULT_RANGE: i32 = 8;

const MAX_USE_DURATION: i32 = 72_000;

/// Charge fraction at which the loading-start sound plays.
const START_SOUND_PERCENT: f32 = 0.2;

/// Charge fraction at which the loading-middle sound plays.
const MID_SOUND_PERCENT: f32 = 0.5;

/// Charge fraction at which the crossbow loads and is fully drawn.
const FULL_CHARGE: f32 = 1.0;

const ARROW_POWER: f32 = 3.15;

const FIREWORK_POWER: f32 = 1.6;

const SHOOT_UNCERTAINTY: f32 = 1.0;

/// Firework rockets cost more durability than arrows.
const FIREWORK_DURABILITY_USE: i32 = 3;

/// Fireworks launch this far below the shooter's eyes.
const FIREWORK_SPAWN_EYE_OFFSET: f32 = 0.15;

const LOADING_SOUND_VOLUME: f32 = 0.5;

const LOADING_END_PITCH_RANDOM_RANGE: f32 = 0.5;
const LOADING_END_PITCH_BASE: f32 = 1.0;
const LOADING_END_PITCH_OFFSET: f32 = 0.2;

const SHOT_PITCH_RANDOM_RANGE: f32 = 0.5;
const SHOT_PITCH_BASE: f32 = 1.8;
const SHOT_PITCH_HIGH_OFFSET: f32 = 0.63;
const SHOT_PITCH_LOW_OFFSET: f32 = 0.43;

/// Default charging sounds when no enchantment overrides them.
static DEFAULT_SOUNDS: CrossbowChargingSounds = CrossbowChargingSounds {
    start: Some(&sound_events::ITEM_CROSSBOW_LOADING_START),
    mid: Some(&sound_events::ITEM_CROSSBOW_LOADING_MIDDLE),
    end: Some(&sound_events::ITEM_CROSSBOW_LOADING_END),
};

/// Loads ammo over its charge time, then fires every loaded projectile at once.
///
/// The sound-played flags live on the item, as in vanilla, so they are shared
/// by every crossbow being charged at the same time.
#[item_behavior(class = "CrossbowItem")]
pub struct CrossbowItem {
    #[json_arg(value)]
    start_sound_played: AtomicBool,
    #[json_arg(value)]
    mid_load_sound_played: AtomicBool,
}

impl CrossbowItem {
    /// Creates the behavior with the vanilla initial sound flags.
    #[must_use]
    pub const fn new(start_sound_played: bool, mid_load_sound_played: bool) -> Self {
        Self {
            start_sound_played: AtomicBool::new(start_sound_played),
            mid_load_sound_played: AtomicBool::new(mid_load_sound_played),
        }
    }

    /// Returns whether the crossbow holds loaded projectiles.
    #[must_use]
    pub fn is_charged(stack: &ItemStack) -> bool {
        stack
            .get(CHARGED_PROJECTILES)
            .is_some_and(|projectiles| !projectiles.items().is_empty())
    }

    /// Returns the ticks needed to load the crossbow, after Quick Charge.
    #[must_use]
    pub fn get_charge_duration(crossbow: &ItemStack) -> i32 {
        let seconds =
            enchantment_helper::modify_crossbow_charging_time(crossbow, MAX_CHARGE_DURATION);
        (seconds * TICKS_PER_SECOND as f32).floor() as i32
    }

    fn get_power_for_time(time_held: i32, crossbow: &ItemStack) -> f32 {
        (time_held as f32 / Self::get_charge_duration(crossbow) as f32).min(FULL_CHARGE)
    }

    fn get_shooting_power(projectiles: &ChargedProjectiles) -> f32 {
        if projectiles
            .items()
            .iter()
            .any(|projectile| projectile.item() == &*vanilla_items::FIREWORK_ROCKET)
        {
            FIREWORK_POWER
        } else {
            ARROW_POWER
        }
    }

    fn get_charging_sounds(crossbow: &ItemStack) -> &'static CrossbowChargingSounds {
        enchantment_helper::pick_highest_level(crossbow, |effects| effects.crossbow_charging_sounds)
            .unwrap_or(&DEFAULT_SOUNDS)
    }

    fn get_shot_pitch(index: usize) -> f32 {
        if index == 0 {
            return 1.0;
        }
        let offset = if index & 1 == 1 {
            SHOT_PITCH_HIGH_OFFSET
        } else {
            SHOT_PITCH_LOW_OFFSET
        };
        1.0 / (rand::random::<f32>() * SHOT_PITCH_RANDOM_RANGE + SHOT_PITCH_BASE) + offset
    }

    /// Draws ammo into `charged_projectiles`; returns whether anything loaded.
    fn try_load_projectiles(&self, shooter: &Player, crossbow: &mut ItemStack) -> bool {
        let Some((ammo, slot)) = shooter.get_ammo(crossbow) else {
            return false;
        };
        // Steel templates can reject stacks that vanilla accepts, so check before
        // drawing to keep invalid ammo in the inventory instead of consuming it.
        if let Err(error) = ItemStackTemplate::from_stack(&ammo.copy_with_count(1)) {
            log::warn!("cannot load invalid ammo into crossbow: {error}");
            return false;
        }
        let drawn = self.draw(crossbow, &ammo, slot, shooter);
        if drawn.is_empty() {
            return false;
        }
        let projectiles = ChargedProjectiles::of_non_empty(&drawn);
        if projectiles.items().len() != drawn.len() {
            log::warn!("Tried to load invalid items as charged projectiles");
        }
        crossbow.set(CHARGED_PROJECTILES, projectiles);
        true
    }

    /// Fires and clears every loaded projectile.
    fn perform_shooting(
        &self,
        world: &Arc<World>,
        shooter: &Arc<Player>,
        hand: InteractionHand,
        crossbow: &mut ItemStack,
        power: f32,
        uncertainty: f32,
    ) {
        let Some(charged) = crossbow.get(CHARGED_PROJECTILES).cloned() else {
            return;
        };
        crossbow.set(CHARGED_PROJECTILES, ChargedProjectiles::empty());
        if charged.items().is_empty() {
            return;
        }

        let projectiles = charged
            .items()
            .iter()
            .map(ItemStackTemplate::create)
            .collect::<Vec<_>>();
        let weapon_item = crossbow.item();
        let shooter_entity: SharedEntity = Arc::<Player>::clone(shooter);
        // Vanilla marks crossbow shots as critical whenever a player fires them.
        self.shoot(
            world,
            shooter,
            &shooter_entity,
            hand,
            crossbow,
            &projectiles,
            power,
            uncertainty,
            true,
        );
        // TODO: trigger the `shot_crossbow` advancement criterion once advancements exist.
        shooter.award_stat(&vanilla_stat_types::ITEM_USED, weapon_item);
    }

    fn play_loading_sound(user: &dyn LivingEntity, world: &World, sound: Option<SoundEventRef>) {
        if let Some(sound) = sound {
            world.play_sound_at(
                sound,
                SoundSource::Players,
                user.position(),
                LOADING_SOUND_VOLUME,
                1.0,
                None,
            );
        }
    }
}

impl ItemBehavior for CrossbowItem {
    fn use_item(&self, context: &mut UseItemContext) -> InteractionResult {
        let mut crossbow = context.inv.with_item(|item| item.clone());
        if let Some(charged) = crossbow.get(CHARGED_PROJECTILES)
            && !charged.items().is_empty()
        {
            let power = Self::get_shooting_power(charged);
            self.perform_shooting(
                context.world,
                context.player,
                context.hand,
                &mut crossbow,
                power,
                SHOOT_UNCERTAINTY,
            );
            context.inv.with_item(|item| *item = crossbow);
            return InteractionResult::Consume;
        }

        if context.player.get_ammo(&crossbow).is_none() {
            return InteractionResult::Fail;
        }
        self.start_sound_played.store(false, Ordering::Relaxed);
        self.mid_load_sound_played.store(false, Ordering::Relaxed);
        context.player.start_using_item(context.hand);
        InteractionResult::Consume
    }

    fn get_use_animation(&self, _stack: &ItemStack) -> ItemUseAnimation {
        ItemUseAnimation::Crossbow
    }

    fn get_use_duration(&self, _stack: &ItemStack, _user: &dyn LivingEntity) -> i32 {
        MAX_USE_DURATION
    }

    fn on_use_tick(
        &self,
        world: &Arc<World>,
        user: LivingEntityRef<'_>,
        stack: &mut ItemStack,
        ticks_remaining: i32,
    ) {
        let living = user.living();
        let sounds = Self::get_charging_sounds(stack);
        let ticks_used = self.get_use_duration(stack, living) - ticks_remaining;
        let tick_percent = ticks_used as f32 / Self::get_charge_duration(stack) as f32;
        if tick_percent < START_SOUND_PERCENT {
            self.start_sound_played.store(false, Ordering::Relaxed);
            self.mid_load_sound_played.store(false, Ordering::Relaxed);
        }

        if tick_percent >= START_SOUND_PERCENT
            && !self.start_sound_played.swap(true, Ordering::Relaxed)
        {
            Self::play_loading_sound(living, world, sounds.start);
        }

        if tick_percent >= MID_SOUND_PERCENT
            && !self.mid_load_sound_played.swap(true, Ordering::Relaxed)
        {
            Self::play_loading_sound(living, world, sounds.mid);
        }

        // Steel's ammo lookup is player-only; mobs do not charge crossbows yet.
        let Some(player) = user.entity().as_player() else {
            return;
        };
        if tick_percent >= FULL_CHARGE
            && !Self::is_charged(stack)
            && self.try_load_projectiles(player, stack)
            && let Some(sound) = sounds.end
        {
            let pitch = 1.0
                / (rand::random::<f32>() * LOADING_END_PITCH_RANDOM_RANGE + LOADING_END_PITCH_BASE)
                + LOADING_END_PITCH_OFFSET;
            world.play_sound_at(
                sound,
                living.sound_source(),
                living.position(),
                1.0,
                pitch,
                None,
            );
        }
    }

    fn release_using(
        &self,
        stack: &mut ItemStack,
        _world: &Arc<World>,
        user: LivingEntityRef<'_>,
        time_left: i32,
    ) -> bool {
        let time_held = self.get_use_duration(stack, user.living()) - time_left;
        Self::get_power_for_time(time_held, stack) >= FULL_CHARGE && Self::is_charged(stack)
    }

    fn use_on_release(&self, stack: &ItemStack) -> bool {
        stack.is(&vanilla_items::CROSSBOW)
    }

    fn as_projectile_weapon(&self) -> Option<&dyn ProjectileWeaponItem> {
        Some(self)
    }
}

impl ProjectileWeaponItem for CrossbowItem {
    fn is_supported_held_ammo(&self, stack: &ItemStack) -> bool {
        self.is_supported_ammo(stack) || stack.is(&vanilla_items::FIREWORK_ROCKET)
    }

    fn is_supported_ammo(&self, stack: &ItemStack) -> bool {
        stack.item().has_tag(&ItemTag::ARROWS)
    }

    fn get_default_projectile_range(&self) -> i32 {
        DEFAULT_RANGE
    }

    fn get_durability_use(&self, projectile: &ItemStack) -> i32 {
        if projectile.is(&vanilla_items::FIREWORK_ROCKET) {
            FIREWORK_DURABILITY_USE
        } else {
            1
        }
    }

    fn create_projectile(
        &self,
        world: &Arc<World>,
        shooter: LivingEntityRef<'_>,
        weapon: &ItemStack,
        projectile: &mut ItemStack,
        is_crit: bool,
    ) -> Option<SharedEntity> {
        if projectile.is(&vanilla_items::FIREWORK_ROCKET) {
            let shooter_entity = shooter.entity();
            let position = shooter_entity.position();
            let spawn_position = DVec3::new(
                position.x,
                shooter_entity.get_eye_y() - f64::from(FIREWORK_SPAWN_EYE_OFFSET),
                position.z,
            );
            let rocket = FireworkRocketEntity::launched(
                &vanilla_entities::FIREWORK_ROCKET,
                next_entity_id(),
                spawn_position,
                Arc::downgrade(world),
                projectile.clone(),
            );
            rocket.set_shot_at_angle(true);
            rocket.set_owner_entity(Some(shooter_entity));
            return Some(Arc::new(rocket));
        }

        let arrow = self.create_arrow_projectile(world, shooter, weapon, projectile, is_crit)?;
        if let Some(arrow) = arrow.as_arrow_projectile() {
            arrow.set_sound_event(&sound_events::ITEM_CROSSBOW_HIT);
        }
        Some(arrow)
    }

    fn shoot_projectile(
        &self,
        shooter: &Player,
        projectile: &dyn Projectile,
        index: usize,
        power: f32,
        uncertainty: f32,
        angle: f32,
    ) {
        let (yaw, pitch) = shooter.rotation();
        // Vanilla `Entity.calculateUpVector`: the view vector pitched up 90 degrees.
        let up = shooter.calculate_view_vector(pitch - 90.0, yaw).as_vec3();
        let half_angle = angle.to_radians() * 0.5;
        // JOML `Quaternionf.setAngleAxis` scales the axis without normalizing it.
        let (sin, cos) = half_angle.sin_cos();
        let rotation = Quat::from_xyzw(up.x * sin, up.y * sin, up.z * sin, cos);
        let shot = rotation * shooter.look_angle().as_vec3();
        projectile.shoot(shot.as_dvec3(), power, uncertainty);

        shooter.get_world().play_sound_at(
            &sound_events::ITEM_CROSSBOW_SHOOT,
            shooter.sound_source(),
            shooter.position(),
            1.0,
            Self::get_shot_pitch(index),
            None,
        );
    }
}
