//! Thrown trident projectile entity: a single-hit arrow that can return to its
//! owner with Loyalty.

use std::sync::{Arc, Weak};

use glam::DVec3;
use parking_lot::{MappedMutexGuard, MutexGuard};
use simdnbt::borrow::NbtCompound as BorrowedNbtCompoundView;
use simdnbt::owned::NbtCompound;
use steel_macros::entity_behavior;
use steel_protocol::packets::game::SoundSource;
use steel_registry::data_components::vanilla_components::{
    ENCHANTMENT_GLINT_OVERRIDE, INTANGIBLE_PROJECTILE,
};
use steel_registry::entity_type::EntityTypeRef;
use steel_registry::item_stack::ItemStack;
use steel_registry::vanilla_entity_data::{AbstractArrowEntityData, ThrownTridentEntityData};
use steel_registry::{sound_events, vanilla_damage_types, vanilla_entities, vanilla_items};
use steel_utils::locks::SyncMutex;
use steel_utils::nbt::NbtValueInput as _;
use steel_utils::{BlockPos, DowncastType, DowncastTypeKey};

use crate::enchantment_helper::{self, EnchantmentDamageContext, EnchantmentPostAttackContext};
use crate::entity::damage::DamageSource;
use crate::entity::projectile::{
    ARROW_GRAVITY, AbstractArrow, ArrowBase, ArrowPickup, Projectile, ProjectileDeflection,
    compute_margin, get_entity_hit_result,
};
use crate::entity::{
    Entity, EntityBase, EntityBaseLoad, EntityHitResult, EntitySyncedData, LivingEntityRef,
    ProjectileBase, RemovalReason, SharedEntity,
};
use crate::inventory::container::Container as _;
use crate::physics::{MoveResult, MoverType};
use crate::player::Player;
use crate::world::{ClipHitResult, World};

/// Spawn offset below the thrower's eye.
const SPAWN_EYE_OFFSET: f64 = 0.1_f32 as f64;

const WATER_INERTIA: f32 = 0.99;

const BASE_DAMAGE: f32 = 8.0;

/// Ticks in ground after which a trident counts as having dealt damage, which
/// starts the Loyalty return.
const IN_GROUND_RETURN_TICKS: i32 = 4;

/// Per-loyalty-level fraction of the vertical distance to the owner's eye
/// closed each tick.
const RETURN_VERTICAL_PULL: f64 = 0.015;

/// Per-loyalty-level acceleration toward the owner's eye.
const RETURN_ACCELERATION: f64 = 0.05;

/// Velocity kept each tick while returning.
const RETURN_VELOCITY_RETENTION: f64 = 0.95;

/// Extra distance past a non-player owner's width at which the trident is
/// discarded on return.
const NON_PLAYER_OWNER_REACH: f64 = 1.0;

const RETURN_SOUND_VOLUME: f32 = 10.0;

/// Height above the trident at which an unreturnable trident drops its item.
const DROP_ITEM_OFFSET: f32 = 0.1;

const ENTITY_SEARCH_INFLATE: f64 = 1.0;

/// Deflection power applied after hitting an entity.
const HIT_DEFLECTION_POWER: DVec3 = DVec3::new(0.02, 0.2, 0.02);

/// A thrown trident.
#[entity_behavior(class = "ThrownTrident")]
pub struct ThrownTridentEntity {
    base: EntityBase,
    entity_type: EntityTypeRef,
    entity_data: SyncMutex<ThrownTridentEntityData>,
    projectile_base: ProjectileBase,
    arrow_base: ArrowBase,
    state: SyncMutex<ThrownTridentState>,
}

#[derive(Default)]
struct ThrownTridentState {
    /// Set once the trident has hit an entity or rested in ground; it then
    /// stops hitting entities and may return with Loyalty.
    dealt_damage: bool,
    /// Ticks spent returning, used to play the return sound once.
    return_tick_count: i32,
}

// SAFETY: This key is owned by Steel and uniquely identifies `ThrownTridentEntity`.
unsafe impl DowncastType for ThrownTridentEntity {
    const TYPE_KEY: DowncastTypeKey = DowncastTypeKey::new("steel:entity/thrown_trident");
}

impl ThrownTridentEntity {
    /// Creates a new trident with no owner.
    #[must_use]
    pub fn new(entity_type: EntityTypeRef, id: i32, position: DVec3, world: Weak<World>) -> Self {
        Self {
            base: EntityBase::new(id, position, entity_type.dimensions, world),
            entity_type,
            entity_data: SyncMutex::new(ThrownTridentEntityData::new()),
            projectile_base: ProjectileBase::new(),
            arrow_base: Self::new_arrow_base(),
            state: SyncMutex::new(ThrownTridentState::default()),
        }
    }

    /// Creates a trident from saved base data.
    #[must_use]
    pub fn from_saved(entity_type: EntityTypeRef, load: EntityBaseLoad) -> Self {
        Self {
            base: EntityBase::from_load(load, entity_type.dimensions),
            entity_type,
            entity_data: SyncMutex::new(ThrownTridentEntityData::new()),
            projectile_base: ProjectileBase::new(),
            arrow_base: Self::new_arrow_base(),
            state: SyncMutex::new(ThrownTridentState::default()),
        }
    }

    fn new_arrow_base() -> ArrowBase {
        ArrowBase::new(
            &sound_events::ITEM_TRIDENT_HIT_GROUND,
            ItemStack::new(&vanilla_items::TRIDENT),
        )
    }

    /// Creates a thrown trident at the thrower's eye, owned by the thrower. The
    /// trident has no firing weapon; its own item acts as the weapon.
    #[must_use]
    pub fn from_owner(
        id: i32,
        world: Weak<World>,
        owner: LivingEntityRef<'_>,
        trident_item: &mut ItemStack,
    ) -> Self {
        let position = owner.entity().position();
        let spawn_position = DVec3::new(
            position.x,
            owner.entity().get_eye_y() - SPAWN_EYE_OFFSET,
            position.z,
        );

        let entity = Self::new(&vanilla_entities::TRIDENT, id, spawn_position, world);
        entity
            .arrow_base()
            .set_pickup_item_stack(trident_item.clone());
        entity.apply_components_from_item_stack(trident_item);
        if trident_item.has(INTANGIBLE_PROJECTILE) {
            trident_item.remove(INTANGIBLE_PROJECTILE);
            entity.arrow_base().set_pickup(ArrowPickup::CreativeOnly);
        }
        entity.arrow_set_owner(Some(owner.entity()));

        entity.refresh_loyalty();
        entity
            .entity_data
            .lock()
            .id_foil
            .set(Self::has_foil(trident_item));
        entity
    }

    /// `TridentItem` keeps the default `Item.isFoil`, so only the glint override
    /// and enchantments matter.
    fn has_foil(stack: &ItemStack) -> bool {
        stack
            .get(ENCHANTMENT_GLINT_OVERRIDE)
            .copied()
            .unwrap_or_else(|| stack.is_enchanted())
    }

    fn loyalty(&self) -> i8 {
        *self.entity_data.lock().id_loyalty.get()
    }

    fn refresh_loyalty(&self) {
        let acceleration = enchantment_helper::get_trident_return_to_owner_acceleration(
            &self.arrow_base().pickup_item_stack(),
            self,
        );
        self.entity_data
            .lock()
            .id_loyalty
            .set(acceleration.clamp(0, i32::from(i8::MAX)) as i8);
    }

    fn dealt_damage(&self) -> bool {
        self.state.lock().dealt_damage
    }

    fn set_dealt_damage(&self, dealt_damage: bool) {
        self.state.lock().dealt_damage = dealt_damage;
    }

    fn is_acceptable_return_owner(owner: &SharedEntity) -> bool {
        owner.is_alive() && !owner.is_spectator()
    }

    /// Steers the trident back toward its owner while Loyalty applies.
    fn tick_loyalty_return(&self) {
        let loyalty = self.loyalty();
        let Some(owner) = self.get_owner() else {
            return;
        };
        if loyalty <= 0 || !(self.dealt_damage() || self.no_physics()) {
            return;
        }

        if !Self::is_acceptable_return_owner(&owner) {
            if self.arrow_base().pickup() == ArrowPickup::Allowed {
                let _ = self.spawn_at_location_with_offset(
                    self.arrow_pickup_item(),
                    DVec3::new(0.0, f64::from(DROP_ITEM_OFFSET), 0.0),
                );
            }
            self.set_removed(RemovalReason::Discarded);
            return;
        }

        let owner_position = owner.position();
        let owner_eye = DVec3::new(owner_position.x, owner.get_eye_y(), owner_position.z);
        let position = self.position();
        if owner.as_player().is_none()
            && position.distance(owner_eye)
                < f64::from(owner.base().dimensions().width) + NON_PLAYER_OWNER_REACH
        {
            self.set_removed(RemovalReason::Discarded);
            return;
        }

        self.set_no_physics(true);
        let to_owner = owner_eye - position;
        let loyalty = f64::from(loyalty);
        let pulled = DVec3::new(
            position.x,
            position.y + to_owner.y * RETURN_VERTICAL_PULL * loyalty,
            position.z,
        );
        // A vertical-only move stays in the same chunk column, so this only fails
        // once the trident is no longer live; stop returning instead of
        // accelerating an entity the world no longer owns.
        if let Err(error) = self.try_set_position(pulled) {
            log::debug!(
                "Rejected trident return movement for entity {}: {error}",
                self.id()
            );
            return;
        }
        self.set_velocity(
            self.velocity() * RETURN_VELOCITY_RETENTION
                + to_owner.normalize() * (RETURN_ACCELERATION * loyalty),
        );

        let mut state = self.state.lock();
        if state.return_tick_count == 0 {
            drop(state);
            self.play_sound(&sound_events::ITEM_TRIDENT_RETURN, RETURN_SOUND_VOLUME, 1.0);
            state = self.state.lock();
        }
        state.return_tick_count += 1;
    }
}

impl Entity for ThrownTridentEntity {
    fn base(&self) -> &EntityBase {
        &self.base
    }

    fn entity_type(&self) -> EntityTypeRef {
        self.entity_type
    }

    fn tick(self: Arc<Self>) {
        if self.arrow_in_ground_time() > IN_GROUND_RETURN_TICKS {
            self.set_dealt_damage(true);
        }
        self.tick_loyalty_return();
        if self.is_removed() {
            return;
        }
        Arc::clone(&self).arrow_tick();
    }

    fn get_default_gravity(&self) -> f64 {
        ARROW_GRAVITY
    }

    fn sound_source(&self) -> SoundSource {
        SoundSource::Neutral
    }

    fn is_pushed_by_fluid(&self) -> bool {
        self.arrow_is_pushed_by_fluid()
    }

    fn push_impulse(&self, impulse: DVec3) {
        self.arrow_push_impulse(impulse);
    }

    fn on_above_bubble_column(&self, drag_down: bool, pos: BlockPos) {
        self.arrow_on_above_bubble_column(drag_down, pos);
    }

    fn on_inside_bubble_column(&self, drag_down: bool) {
        self.arrow_on_inside_bubble_column(drag_down);
    }

    fn is_pickable(&self) -> bool {
        self.arrow_is_pickable()
    }

    fn attackable(&self) -> bool {
        self.arrow_is_attackable()
    }

    fn set_no_physics(&self, no_physics: bool) {
        self.arrow_set_no_physics(no_physics);
    }

    fn move_entity(self: Arc<Self>, mover_type: MoverType, delta: DVec3) -> Option<MoveResult> {
        self.arrow_move(mover_type, delta)
    }

    fn spawn_data(&self) -> i32 {
        self.get_owner().map_or(0, |owner| owner.id())
    }

    fn restore_owner_reference(&self, owner: &SharedEntity) {
        self.cache_owner_entity(owner);
    }

    fn projectile_owner_uuid(&self) -> Option<uuid::Uuid> {
        self.owner_uuid()
    }

    fn projectile_owner(&self) -> Option<SharedEntity> {
        self.get_owner()
    }

    fn synced_data(&self) -> Option<&dyn EntitySyncedData> {
        Some(&self.entity_data)
    }

    fn player_touch(self: Arc<Self>, player: &Arc<Player>) {
        if self.owned_by(player.as_ref()) || self.get_owner().is_none() {
            self.arrow_player_touch(player);
        }
    }

    fn with_weapon_item(&self, visitor: &mut dyn FnMut(Option<&ItemStack>)) {
        let weapon = self.arrow_base().pickup_item_stack();
        visitor(Some(&weapon));
    }

    fn save_additional(&self, nbt: &mut NbtCompound) {
        self.save_projectile(nbt);
        self.arrow_save(nbt);
        nbt.insert("DealtDamage", i8::from(self.dealt_damage()));
    }

    fn load_additional(&self, nbt: BorrowedNbtCompoundView<'_, '_>) {
        self.load_projectile(nbt);
        self.arrow_load(nbt);
        self.set_dealt_damage(
            nbt.byte_value("DealtDamage")
                .is_some_and(|value| value != 0),
        );
        self.refresh_loyalty();
    }
}

impl Projectile for ThrownTridentEntity {
    fn projectile_base(&self) -> &ProjectileBase {
        &self.projectile_base
    }

    fn shoot(&self, direction: DVec3, power: f32, uncertainty: f32) {
        self.arrow_shoot(direction, power, uncertainty);
    }

    fn set_owner_entity(&self, owner: Option<&SharedEntity>) {
        self.arrow_set_owner(owner);
    }

    fn apply_on_projectile_spawned(&self, world: &World, pickup_item_stack: &mut ItemStack) {
        self.arrow_apply_on_projectile_spawned(world, pickup_item_stack);
    }

    fn can_hit_entity(&self, entity: &dyn Entity) -> bool {
        self.arrow_can_hit_entity(entity)
    }

    fn on_hit_entity(self: Arc<Self>, entity: &SharedEntity, _location: DVec3) {
        let Some(world) = self.level() else {
            return;
        };

        let owner = self.get_owner();
        let direct_entity: SharedEntity = Arc::<Self>::clone(&self);
        let causing_entity = owner.clone().unwrap_or_else(|| Arc::clone(&direct_entity));
        let damage_source = DamageSource::environment(&vanilla_damage_types::TRIDENT)
            .with_direct_entity(direct_entity)
            .with_causing_entity(causing_entity);

        let weapon_item = self.arrow_base().pickup_item_stack();
        let context = EnchantmentDamageContext::new(
            entity.entity_type(),
            owner.as_ref().map(|owner| owner.entity_type()),
            Some(self.entity_type()),
            &damage_source,
        );
        let damage = enchantment_helper::modify_damage(&weapon_item, &context, BASE_DAMAGE);

        self.set_dealt_damage(true);
        let was_hurt = entity.hurt(&world, &damage_source, damage);
        if was_hurt {
            let context = EnchantmentPostAttackContext::new(entity, &damage_source);
            let kill_trident = || self.kill(&world);
            enchantment_helper::do_post_attack_effects_with_item_source_on_break(
                &world,
                entity.as_ref(),
                Some(weapon_item),
                &context,
                Some(&kill_trident),
            );

            if let Some(mob) = entity.as_living_entity() {
                self.arrow_do_knockback(mob, &damage_source);
                Arc::clone(&self).arrow_do_post_hurt_effects(mob);
            }
        }

        if entity.projectile_receives_side_effects_on_hit(was_hurt) {
            self.play_sound(&sound_events::ITEM_TRIDENT_HIT, 1.0, 1.0);
            let owner_reference = self.owner_reference();
            self.deflect(
                ProjectileDeflection::Reverse,
                Some(entity.as_ref()),
                owner_reference,
                false,
                HIT_DEFLECTION_POWER,
            );
        }
    }

    fn on_hit_block(self: Arc<Self>, hit: &ClipHitResult) {
        // TODO: Channeling summons lightning here through the weapon's
        // `hit_block` enchantment effects once lightning bolts and
        // `EnchantmentHelper.onHitBlock` exist.
        self.arrow_on_hit_block(hit);
    }

    fn should_bounce_on_world_border(&self) -> bool {
        self.arrow_should_bounce_on_world_border()
    }
}

impl AbstractArrow for ThrownTridentEntity {
    fn arrow_base(&self) -> &ArrowBase {
        &self.arrow_base
    }

    fn abstract_arrow_data(&self) -> MappedMutexGuard<'_, AbstractArrowEntityData> {
        MutexGuard::map(self.entity_data.lock(), |data| data.abstract_arrow_mut())
    }

    fn get_weapon_item(&self) -> Option<ItemStack> {
        Some(self.arrow_base().pickup_item_stack())
    }

    /// Hits at most the single nearest entity, and nothing once it has dealt
    /// damage.
    fn find_hit_entities(&self, from: DVec3, to: DVec3) -> Vec<EntityHitResult> {
        if self.dealt_damage() {
            return Vec::new();
        }
        let Some(world) = self.level() else {
            return Vec::new();
        };
        let search_box = self
            .bounding_box()
            .expand_towards(self.velocity())
            .inflate(ENTITY_SEARCH_INFLATE);
        let own_id = self.id();
        get_entity_hit_result(
            world.as_ref(),
            from,
            to,
            search_box,
            compute_margin(self.tick_count()),
            |entity| entity.id() != own_id && self.can_hit_entity(entity),
        )
        .into_iter()
        .collect()
    }

    fn tick_despawn(&self) {
        if self.arrow_base().pickup() != ArrowPickup::Allowed || self.loyalty() <= 0 {
            self.arrow_tick_despawn();
        }
    }

    fn try_pickup(&self, player: &Arc<Player>) -> bool {
        self.arrow_try_pickup(player)
            || self.no_physics()
                && self.owned_by(player.as_ref())
                && player.inventory.lock().add(&mut self.arrow_pickup_item())
    }

    fn arrow_water_inertia(&self) -> f32 {
        WATER_INERTIA
    }
}

#[cfg(test)]
mod tests {
    use steel_registry::init_vanilla_registry;
    use steel_utils::ChunkPos;
    use steel_utils::types::GameType;

    use super::*;
    use crate::behavior::init_behaviors;
    use crate::entity::LivingEntity as _;
    use crate::test_support::{TestPlayerBuilder, fresh_test_world, insert_ready_full_chunk};

    #[test]
    fn trident_hits_once_then_bounces_back() {
        init_vanilla_registry();
        init_behaviors();

        let world_fixture = fresh_test_world("trident_hits_once");
        let world = &world_fixture.world;
        insert_ready_full_chunk(world, ChunkPos::new(0, 0));

        let player = TestPlayerBuilder::new(Arc::clone(world), "Target", 1).build();
        player.base().set_position_local(DVec3::new(0.0, 64.0, 0.0));
        player.set_client_loaded(true);
        player.restore_game_modes(GameType::Survival, None);
        world
            .try_add_entity(Arc::clone(&player) as SharedEntity)
            .expect("player should attach to the loaded chunk");

        let trident = Arc::new(ThrownTridentEntity::new(
            &vanilla_entities::TRIDENT,
            2,
            DVec3::new(0.0, 64.9, 0.5),
            Arc::downgrade(world),
        ));
        trident.set_velocity(DVec3::new(0.0, 0.0, -0.5));
        world
            .try_add_entity(Arc::clone(&trident) as SharedEntity)
            .expect("trident should attach to the loaded chunk");

        let health_before = player.get_health();
        Entity::tick(Arc::clone(&trident));
        let health_after_hit = player.get_health();
        assert!(
            health_after_hit < health_before,
            "the trident should hurt the player"
        );
        assert!(trident.dealt_damage());
        assert!(
            trident.velocity().z > 0.0,
            "the trident should bounce back off its target"
        );
        assert!(
            !trident.is_removed(),
            "unlike arrows, a trident survives its hit"
        );

        // Clear invulnerability so a second hit would land if one were attempted.
        player.living_base().set_invulnerable_time(0);
        trident.set_velocity(DVec3::new(0.0, 0.0, -0.5));
        Entity::tick(Arc::clone(&trident));
        assert!(
            (player.get_health() - health_after_hit).abs() < f32::EPSILON,
            "a trident that dealt damage must not hit again"
        );
    }
}
