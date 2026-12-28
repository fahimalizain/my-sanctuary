import type { AgendaItemRecord } from '../../../types';
import type { Point } from './pointer';

export interface AgendaDragState {
  item: AgendaItemRecord;
  grabOffset: Point;
}
