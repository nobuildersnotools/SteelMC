//! Trident item behavior: charging a throw, or launching a Riptide spin attack.

use std::sync::Arc;

use glam::DVec3;
use steel_macros::item_behavior;
use steel_math::angle::DEG_TO_RAD_F64;
use steel_math::trig;
use steel_protocol::packets::game::SoundSource;
use steel_registry::item_stack::ItemStack;
use steel_registry::sound_event::SoundEventRef;
use steel_registry::sound_events;
use steel_registry::stat::vanilla_stat_types;

use crate::behavior::item::ItemBehavior;
use crate::behavior::{InteractionResult, ItemUseAnimation, UseItemContext};
use crate::enchantment_helper;
use crate::entity::entities::ThrownTridentEntity;
use crate::entity::projectile::{AbstractArrow as _, ArrowPickup, spawn_projectile_from_rotation};
use crate::entity::{Entity as _, LivingEntity, LivingEntityRef, next_entity_id};
use crate::physics::MoverType;
use crate::world::World;

/// Ticks the trident must be held before release throws it.
const THROW_THRESHOLD_TIME: i32 = 10;

/// Damage dealt by a Riptide spin attack.
const SPIN_ATTACK_DAMAGE: f32 = 8.0;

const SPIN_ATTACK_TICKS: i32 = 20;

const PROJECTILE_SHOOT_POWER: f32 = 2.5;

const SHOOT_UNCERTAINTY: f32 = 1.0;

const MAX_USE_DURATION: i32 = 72_000;

/// Upward step taken when a Riptide launch starts on the ground.
const RIPTIDE_GROUND_LIFT: f32 = 1.199_999_9;

/// Behavior for the trident item.
// TODO: Implement the `ProjectileItem` dispenser dispatch.
#[item_behavior(class = "TridentItem")]
pub struct TridentItem;

impl TridentItem {
    fn throw_sound(stack: &ItemStack) -> SoundEventRef {
        enchantment_helper::pick_highest_level(stack, |effects| effects.trident_sound)
            .copied()
            .unwrap_or(&sound_events::ITEM_TRIDENT_THROW)
    }

    /// The look direction scaled to the Riptide strength, computed in `f32`.
    fn riptide_push(yaw: f32, pitch: f32, strength: f32) -> DVec3 {
        let deg_to_rad = DEG_TO_RAD_F64 as f32;
        let x = -trig::sin(yaw * deg_to_rad) * trig::cos(pitch * deg_to_rad);
        let y = -trig::sin(pitch * deg_to_rad);
        let z = trig::cos(yaw * deg_to_rad) * trig::cos(pitch * deg_to_rad);
        let scale = strength / (x * x + y * y + z * z).sqrt();
        DVec3::new(
            f64::from(x * scale),
            f64::from(y * scale),
            f64::from(z * scale),
        )
    }
}

impl ItemBehavior for TridentItem {
    fn use_item(&self, context: &mut UseItemContext) -> InteractionResult {
        let (will_break, riptide_strength) = context.inv.with_item(|item| {
            (
                item.next_damage_will_break(),
                enchantment_helper::get_trident_spin_attack_strength(item),
            )
        });
        if will_break || (riptide_strength > 0.0 && !context.player.is_in_water_or_rain()) {
            return InteractionResult::Fail;
        }

        context.player.start_using_item(context.hand);
        InteractionResult::Consume
    }

    fn get_use_animation(&self, _stack: &ItemStack) -> ItemUseAnimation {
        ItemUseAnimation::Trident
    }

    fn get_use_duration(&self, _stack: &ItemStack, _user: &dyn LivingEntity) -> i32 {
        MAX_USE_DURATION
    }

    fn release_using(
        &self,
        stack: &mut ItemStack,
        world: &Arc<World>,
        user: LivingEntityRef<'_>,
        time_left: i32,
    ) -> bool {
        let Some(player) = world.players.get_by_entity_id(user.entity().id()) else {
            return false;
        };
        let time_held = self.get_use_duration(stack, user.living()) - time_left;
        if time_held < THROW_THRESHOLD_TIME {
            return false;
        }

        let riptide_strength = enchantment_helper::get_trident_spin_attack_strength(stack);
        if riptide_strength > 0.0 && (player.is_passenger() || !player.is_in_water_or_rain()) {
            return false;
        }
        if stack.next_damage_will_break() {
            return false;
        }

        let sound = Self::throw_sound(stack);
        player.award_stat(&vanilla_stat_types::ITEM_USED, stack.item());

        if riptide_strength == 0.0 {
            // Vanilla `addFreshEntity` cannot drop the trident; Steel's add can, so
            // keep the pre-throw stack to give back instead of deleting the item.
            let stack_before_throw = stack.clone();
            stack.hurt_without_breaking(1, player.has_infinite_materials());
            let mut thrown = stack.consume_and_return(1, player.has_infinite_materials());
            let trident = ThrownTridentEntity::from_owner(
                next_entity_id(),
                Arc::downgrade(world),
                user,
                &mut thrown,
            );
            if player.has_infinite_materials() {
                trident.arrow_base().set_pickup(ArrowPickup::CreativeOnly);
            }
            let Some(trident) = spawn_projectile_from_rotation(
                world,
                &player,
                &mut thrown,
                0.0,
                PROJECTILE_SHOOT_POWER,
                SHOOT_UNCERTAINTY,
                trident,
            ) else {
                *stack = stack_before_throw;
                return false;
            };
            world.play_sound_at(
                sound,
                SoundSource::Players,
                trident.position(),
                1.0,
                1.0,
                None,
            );
            return true;
        }

        let Some(hand) = player.active_item_use_hand() else {
            return false;
        };
        stack.hurt_without_breaking(1, player.has_infinite_materials());
        let (yaw, pitch) = player.rotation();
        player.push_impulse(Self::riptide_push(yaw, pitch, riptide_strength));
        player.start_auto_spin_attack(SPIN_ATTACK_TICKS, SPIN_ATTACK_DAMAGE, hand, stack.clone());
        if player.on_ground() {
            let _ = Arc::clone(&player).move_entity(
                MoverType::SelfMovement,
                DVec3::new(0.0, f64::from(RIPTIDE_GROUND_LIFT), 0.0),
            );
        }
        world.play_sound_at(
            sound,
            SoundSource::Players,
            player.position(),
            1.0,
            1.0,
            None,
        );
        true
    }
}
